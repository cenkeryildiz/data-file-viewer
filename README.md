# Data File Viewer

A VS Code extension for opening, querying, plotting and safely editing data
files, with a read-only MATLAB browser and a native PDF editor alongside.
Everything runs locally in bundled Rust workers: using the installed extension
needs no Python, Conda, Cargo, MATLAB, Office, database server or TeX system.
The table interface is based on
[vs-duckdb-viewer](https://github.com/caioricciuti/vs-duckdb-viewer).

- **Data files:** `.duckdb`, `.parquet`, `.csv`, `.dta` (Stata),
  `.arrow`/`.arrows`/`.feather` (Arrow IPC), `.xlsx`, `.xlsb`, `.ods`, `.xls`,
  password-protected `.xlsx`/`.xlsb`, `.db`/`.sqlite` (SQLite), kdb+ tables and
  `.mat` (MATLAB Level-5 and v7.3). A sidebar lists the tables (drag its right edge to resize it), a SQL box
  queries them, and a grid shows the result with sorting, filters, column
  statistics, calculated columns, charts and cell editing.
- **PDF files:** read, search, navigate by headings, mark text and add notes,
  edit and add text, pictures and form fields, insert and edit LaTeX formulas
  (opt-in), and rotate, reorder or delete pages. Changes are saved to a new,
  verified copy; the original PDF is never modified.

This is version **1.0.16**.

## Platforms and installation

| Platform | Status |
| --- | --- |
| macOS Apple silicon (arm64) | Supported |
| Windows, Linux, macOS Intel | Unqualified: no package is published |

Download the VSIX for your platform from the
[latest release](https://github.com/cenkeryildiz/data-file-viewer/releases/latest),
then run **Extensions: Install from VSIX…** in VS Code, or:

```sh
code --install-extension data-file-viewer-1.0.16-darwin-arm64.vsix
```

Data files and existing `dataFileViewer` settings are kept across upgrades.
Opening data requires Workspace Trust.

## Opening files

| Format | Opens on double-click | Cell editing | Saving calculated columns |
| --- | --- | --- | --- |
| `.parquet`, `.csv` | Yes | Yes | Yes |
| `.arrow`, `.arrows`, `.feather` | Yes | Yes | Yes |
| `.duckdb`, `.sqlite` | Yes | Yes | No |
| `.db` | No: use **Open With… → Data File Viewer (SQLite)** | Yes | No |
| `.xlsx` | Yes | Yes, one cell at a time | No |
| `.xlsb`, `.ods`, `.xls`, encrypted `.xlsx`/`.xlsb` | Yes | No (read-only) | No |
| `.dta` (Stata) | Yes | No (read-only) | No |
| kdb+ table files (inside a `…_kdb/` folder) | Yes, inside VS Code | No (read-only) | No |
| `.mat` (MATLAB) | Yes, in **MAT Viewer** | No (read-only) | No |
| `.pdf` | No: use **Open With… → PDF Viewer (Data File Viewer)** | Into a new copy | No |

`.db` is deliberately not claimed automatically, because many unrelated
formats use that extension. The PDF editor is registered as an optional
editor, so it never replaces your default PDF viewer unless you raise its
priority. If another editor opens a supported file, right-click it and choose
**Open With… → Data File Viewer**. For extensionless kdb+ files use **Open in
Data File Viewer** in the Explorer context menu.

Single-table formats (`.parquet`, `.csv`, `.dta`, Arrow) appear as one sidebar
entry named after the file. The first table is previewed as soon as a file
opens. Its editable SQL contains `LIMIT 100` on a separate line. Remove that line and run the query to see the full table. **Undo** goes back to the query before, your own included. Turn auto-preview off with
`dataFileViewer.previewFirstTableOnOpen` if very large files should open
without running a query.

`.duckdb` files are read by the bundled DuckDB 2.0 engine, which opens the DuckDB
2.0 storage format and the older ones. A file in a newer format is refused with a
message; write it with `ATTACH '…' (STORAGE_VERSION 'v2.0.0')` to open it here.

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
with no header inferred. Dynamic, relative, external, union, invalid,
duplicate or over-budget names are reported as unavailable with the reason.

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
  edit. Rules are not evaluated, so every applicable rule asks, even for a
  valid value. Declining changes nothing. The confirmation is recorded (as
  digests of the rules, never their text or your value) in the edit receipt.
  Malformed or extension rules whose coverage cannot be determined block the
  edit.
- **Protected sheets** refuse edits, including a sheet whose protection record
  is present but disabled.

**Formula inspector.** On a raw worksheet, double-click, **Enter** or **F2** on
a formula cell opens a read-only inspector (**Esc** closes it and returns to the
cell): the stored formula text exactly, its cached result, and
its precedents highlighted in colour (same-sheet cells, ranges, rows and
columns; other sheets listed with a jump; static names resolved; structured
references through the workbook's tables). Shared and array formulas show the
master formula translated to the cell. External references, `INDIRECT`,
`OFFSET` and other dynamic references are shown as text with the reason they
cannot be traced; this-row (`[@Col]`) and multi-sheet references are listed but
not highlighted. Nothing is recalculated and the workbook is never marked
changed. The first inspection on a worksheet re-reads it. On value cells,
double-click opens the ordinary cell inspector.

**`.xlsb`, `.ods` and legacy `.xls`** open read-only (values), with
no edit controls. Formulas show their saved results without recalculation,
number formats are not applied (a date shows its underlying number), and
columns are text named by their letters. Imports are limited to 1 million cells
for `.xlsb` and `.ods` and 4 million for `.xls`; a file whose reader would have
to skip or repair content is refused rather than shown altered.

**Password-protected workbooks** open read-only after a password prompt. The
password is used only to open the file and is never written to disk, logs,
settings, drafts, receipts or recovery files. A wrong password is refused
without revealing anything about the content, and cancelling opens nothing.
**This reader does not verify the encrypted package's integrity**; the prompt
says so, and encrypted files should be opened only from a source you trust.
Encrypted `.xls`/`.ods` and unsupported encryption schemes are refused.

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
never fully densified. v7.3 variables are read slice by slice, decompression is
capped, and corrupt chunks, cyclic or dangling references and index overflow
are refused. A dense preview is limited to 10,000 cells. MAT v4 is unsupported;
MATLAB objects, function handles and HDF5 objects without a MATLAB class appear
as metadata marked unsupported. Refresh reopens the source and drops handles
from the previous version. There are no Save or edit controls.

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
- **Empty cells** display blank. A tooltip distinguishes SQL NULL, an empty string, and whitespace-only text. Literal text and zero are displayed as entered; the underlying values and rows are preserved. Large results show **Loading rows…** while fetching the visible portion.
- **Row counts:** the footer reads, for example, `146 of 146 rows shown`: rows
  visible and rows your query matches (ignoring a trailing `LIMIT`, respecting
  `WHERE`). The total fills in after the rows appear.
- **Cell inspector:** double-click a value cell to see its full value, with
  JSON highlighted. When the result is a plain `SELECT * FROM one_table`, the
  format is editable and Safe Mode is off, the same panel edits and saves the
  cell. Rows are matched by every column's value; if several rows are identical
  in every column, the edit is refused because the row cannot be told apart.
  Joins, aggregates and computed results are view-only.

### SQL queries

The **Query table** selector lists the document's tables and their column
types; choosing one writes its query. **Undo** goes back to the previous query. The **SQL** button on a detected table carries its current
filters, sort and row limit into the editor. The arrow
beside the query (or Alt+Enter) opens it on several lines. Press **Run** or Shift+Enter to execute; a burst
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

**Limits.** Queries run in a separate reader process. A result of up to 100,000
rows is sent to the grid whole. A larger result stays in the worker as a
temporary table and the grid reads 1,000-row windows as you scroll, so a result
of any size within the query memory limit (at most 100,000,000 rows) can be
scrolled end to end, and header sorting runs over the whole result. On such a
result automatic backup highlighting is skipped (**Diff anyway** still reads up
to 100,000 rows), edits apply to loaded rows, range previews cover the first
window, and Copy as LaTeX keeps its 500-row limit.

- `maxResultRows` defaults to 0 (unrestricted); positive values set an optional result cap.
- `queryMemoryMB` defaults to 0 (unrestricted); a positive value sets an optional shared memory budget.
- `queryThreads` defaults to 0 (all available cores), and `queryTimeoutSeconds` defaults to 0 (no deadline).
- These three settings apply to files opened after the change. While a query
  runs, the button shows the elapsed seconds and **Cancel** stops it, whatever
  the time limit.
- Grid queries page large results, including wide rows, through the native worker’s 32 MiB message protocol. A single row must fit one message. SQL text is limited to 256 KiB. At most four readers are kept, and idle ones are released when needed.

**Range previews** use one-based rectangles such as `A1:D929`; SQL-result
ranges require an outer `ORDER BY`. A changed workbook clears stale selections.

### Calculated columns

1. Run a query or open a worksheet, then click **ƒ+** on a column header.
2. Enter a new column name and a SQL expression, such as `price * quantity`,
   `ln(amount)` or `lag(amount) over (order by date)`. Quote names containing
   spaces, for example `"Unit price" * quantity`. Click the info button in the
   expression input to browse searchable function signatures and examples.
   Calculations use the rows returned by the current SQL, including its filters
   and limits.
3. Review the generated SQL and press **Run**. The computed column appears
   directly after the column you chose.

Your previous SQL is kept and **Undo** brings it back. Duplicate or ambiguous names, stale results and
anything other than a single read-only expression are refused. The controls are
unavailable during Live refresh.

**Safe Mode on:** the column exists only in the result. A warning says so when
you run it, and a second one when running another query or closing the view
deletes it.

**Safe Mode off:** saving is offered when the columns were added to a whole
table (`SELECT * FROM table`, with no filter, sort or limit) of a CSV, Parquet,
Arrow or Feather file, so each result row is one file row. Choose **Save into
file** in the prompt. The save uses the same verified backup, change-on-disk
check and atomic replace as a cell edit, and adds only the new columns:
existing values, CSV bytes and file settings stay as they were. It is refused
if the row count would change or an existing column would differ. CSV files
without a header row, and Excel, SQLite, DuckDB, kdb+ and Stata files, refuse
saving and keep the columns result-only.

### Copy a result as a LaTeX table

**Copy as LaTeX** beside the result caption copies the whole current result
(not only the visible rows), or only the rectangle in **Result range** when one is
entered (`A1:C20` is the first three columns and twenty rows; the headers always come
along), to the clipboard as a `table`/`tabular` with
`\hline` rules, using only base LaTeX. Cells appear as the grid displays them,
numeric columns are right-aligned, the ten LaTeX special characters are
escaped, control and bidi characters are replaced, line breaks become spaces,
and non-ASCII text such as Turkish passes through unchanged. Results above 500
rows or 30 columns, or already capped by `dataFileViewer.maxResultRows`, are
refused with a message asking for a smaller range or query; a partial table is never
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

- **⌘-click** (Ctrl-click on Windows and Linux) another column's 📈 to add it to
  the open plot, and again to take it out. Series of similar size share the y
  axis. One that would leave itself or the first series less than a quarter of
  the height gets its own axis on the right, and the names then end in (LHS) or
  (RHS), as in the companion R scripts. Each series has its own colour and dash
  pattern, so the plot also reads in black and white.
- **Drag** across the plot, scroll or pinch to zoom; the zoom follows how far you
  scroll. Zoomed in, the **slider** under the plot (or the arrow keys on it) moves
  the view left or right at the same zoom. **Double-click** or **⟲** resets. **∴** toggles between line and scatter, keeping the zoom and
  hidden series.
- At 3,000 visible points or fewer, markers and hover values appear;
  above that a crosshair remains for reading positions against the axes. Hover
  values are rounded to four significant digits, and whole numbers keep all of
  theirs; the grid has the exact values.
- Zoomed in, the y axis follows the values in view, so small movements look
  larger; resetting the zoom brings the full range back. A zoom stops where
  no series would have two points in view.
- The chart plots exactly the query on screen, including its `WHERE`, joins
  and `LIMIT`. Up to `dataFileViewer.chartMaxPoints` (default and maximum
  200,000) points are drawn exactly. Above that, a number or date axis is
  reduced to 2,000 equal-width x buckets showing each bucket's mean with its
  minimum and maximum, so single-point spikes stay visible; the heading states
  the original count and that the view is reduced. Zooming re-reads the visible
  range, and exact points return once it fits the cap. A category or row-number
  axis above the cap is refused with the real count rather than drawing a
  prefix. Reduced views show no hover values.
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
both modes; cell and calculated-column saves use a separate, host-controlled
path that refuses a file changed on disk, publishes a verified copy and records
a receipt. Keep the backups you need; they stay beside the file, as does an empty
hidden `.dfv-table-lock-…` file that keeps two windows from saving it at once.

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

Open a PDF with **Open With… → PDF Viewer (Data File Viewer)**. The toolbar has
three tabs: **Annotate**, **Edit** and **Organize**, with
**Export** at the top right. A PDF opens in **Annotate**, where nothing in the
page text can be changed. **Find a tool** takes a word such as "redact" and
opens the matching tool, whichever tab it is in. Every change goes through undo/redo history and is
saved by exporting a new PDF, which is re-read to verify it; the original file
is never written. **Export** and **Save As** write the smaller copy: objects no
longer in use are left out, and images and text stay byte for byte the same. A
signed PDF, or one where nothing can be saved, gets the ordinary copy.
Anything the editor cannot change correctly is refused with a
message naming the construct, never applied with a visually wrong result.

### How pages look and what can be edited

On Apple silicon Macs the page is drawn by macOS itself, as in Preview; other
systems use the built-in renderer.

Text can be edited in PDFs from LaTeX, Word, PowerPoint, Acrobat and many other
programs, also on pages with pictures, on rotated pages and inside embedded
forms and table cells. Mirrored or skewed text and text at other than quarter
turns are refused, as are fonts that use predefined character maps (CMaps).
Scanned pages have no text to edit.

### Protected PDFs

A PDF its author has protected, but that opens without a password, is view-only:
you can read and search it, and changes and export are refused. Copying follows
the author's setting. A PDF that needs a password to open is not supported yet.

### Reading

Page navigation, zoom (buttons, percentage entry, trackpad), page thumbnails,
text selection and copying (Shift with the arrow keys extends a selection), and
a list of the document's comments.

**Outline.** Shows the PDF's own bookmarks or automatically detects headings
from its text. Detected headings may miss or misread some headings. Scanned
pages without a text layer cannot be analysed.

**Search** (Command-F) can be limited to **Text**, **Headings** or **Comments**, with
case-sensitive and whole-word options. A word split at the end of a line is
found as one word. Heading search uses the detected outline and
jumps to the matching heading. A scope the document cannot provide is shown disabled;
searching formula sources is unsupported.

### Annotate

The marking menu highlights, underlines or strikes through selected text. Use
its colour palette for highlights and notes. **Add note** attaches a note to
a selection, or lets you click a location on the page. The comments panel
lists notes and marks and supports editing or deletion.

Use **Shapes**, **Sketch** or **Text box**, then drag on the page. The shapes
menu includes rectangles, ovals, lines, arrows and callouts. Use the colour
and thickness controls to choose their appearance. Select a drawing to move
or resize it. Rectangles, ovals and polygons support changing their interior
fill. Text boxes and callouts currently support ASCII text.

**Word count** shows the number of words in the document's text layer.

### Edit

- **Paragraphs:** turn on **Edit Text** and click a paragraph to change it on
  the page. Its lines are wrapped again in the document's own font, with a
  preview before you apply. Formulas inside the text move as one piece, and
  links and underlines go with their words. Drag its handles to move it or
  change its width. If it needs more rows, what is underneath moves down to
  make room, as far as the bottom margin, and a box around the text or a table row grows;
  the preview shows it before you apply. Two switches, both off at first, help
  when that is not enough: **Adjust text** sets the paragraph slightly closer
  and smaller (at least 95% of its size), and **Adjust pictures** makes the
  pictures below slightly smaller (at least 90%). Several edits never go below
  these limits, and a shorter text gets the original sizes back. When the page is
  full, **Adjust text** also lets the text go on to the next page by itself, and
  never adds a page. With it off, **Continue on the next page** asks first. Either way it carries the
  last lines, or whole paragraphs, pictures and rules below them, onto the next
  pages, up to four in all; links, underlines, formulas and tags follow the text.
  If the next page is missing or cannot take them and **Adjust text** is off,
  the button offers to add a page of the same size, without a header or page number. Look at the preview on the next
  page too: an unusual header there can be mistaken for text. Many full pages are
  still refused, for example slides and pages in columns. Apply
  commits the edit and any movement in one undo step.
- **Missing letters:** PDFs usually embed only the letters they use. When you
  type one the font lacks, such as `ğ` or `€`, the editor adds its shape from
  the original font or a closely matching one, offers another font, or refuses.
  It never leaves a blank or a box in place of the letter.
- **Formulas in text** keep their spacing, and a row ends inside one only after
  an operator or a relation sign.
- **Lines:** text that is not part of a paragraph opens as a single line. The
  rest of the line moves with a changed word, and text in another column stays.
  A full line closes up its word spaces slightly; a heading or other line on its
  own can also grow into the empty space beside it. Recognised centred and
  right-aligned rows keep their alignment.
- **Edit this line only** appears when a paragraph edit is refused. It changes
  that line and leaves the rest of the paragraph where it is.
- **Style:** bold, italic, underline, size, colour, alignment and bulleted or
  numbered lists apply to selected text where the document's fonts and layout
  allow it. Beside the quick colours, the colour wheel opens a palette with
  every colour. While you edit a paragraph, **Left**, **Centre**, **Right** and
  **Justify** are in the side panel and align it within its column. Highlights start with the colours of macOS Preview and have the
  same palette under **More colours…**.
- **Add text:** click on the page, choose a font and size, and type. The result
  is ordinary text you can edit again.
- **Pictures and shapes:** click one to move, resize, rotate, flip, crop,
  replace, align, restack or delete it. **Align** lines it up with the area the
  page's text fills: left, centre or right, and top, middle or bottom. To line up
  one with another, click the first, then Shift-click the second. A move, new size,
  turn, crop or alignment is a preview until you press **Apply** or Enter.
  When a new size, a crop or a deletion changes how much room it takes, the text
  and pictures below move with it; press **Move text below** in the preview to
  leave them in place. The choice is remembered. They also stay, with a message,
  when the page has no room or something beside the picture is in the way.
  **Add image** places a PNG or JPEG of up to 4 MB and 4 million pixels.
- **Other scripts:** Hebrew, Arabic, Devanagari and Thai lines can be replaced
  or inserted when a suitable font is installed, but not restyled or re-wrapped.
  Vertical text is limited to replacing a single column.
- **Layers and reading order:** tabs in the sidebar, shown when the PDF has
  layers or tags. Show, hide and rename layers; reorder tags, describe pictures,
  tag a selection, mark decoration and run a basic accessibility check. The check
  does not certify PDF/UA or PDF/A.
- A change is refused when it would run into other content or cannot be read
  back correctly. Not every paragraph can be edited.

### Forms

In the **Edit** tab, click a field to fill or reset it. **Add field** creates
text, date, checkbox, radio, dropdown, list and button fields; their settings,
position, size and tab order can be changed, and fields can be duplicated or
deleted. **Make a completed copy** turns the filled values into fixed page
content. Document scripts are never run, nothing is submitted over the network,
and signing and XFA forms are not supported.

### Document

- **Word count:** one click in **Annotate** shows the number of words in the
  document's text layer.

### Formulas

Off by default. Turn on **Data File Viewer: Formula Editing**
(`dataFileViewer.formulaEditing`) in Settings, then reopen the PDF; the **Insert
Formula** and **Edit Formula** tools then appear in the **Edit** tab.
While the setting is off the tools are hidden and the editor refuses every
formula request.

- **Insert Formula:** click where the formula's baseline should start, type
  LaTeX, choose display style and size in points, and apply. The formula is
  placed as vector shapes in one isolated drawing object; no font or text is
  added to the page, so a formula cannot be selected, copied or searched.
- **Edit Formula:** click a formula inserted by this editor to change its
  source, size or style, longer or shorter. Insert, edit, undo, redo and export
  all go through the same history; the exported PDF can be reopened and the
  formula edited again.
- **Replace a pdfTeX formula:** use **Edit Formula** on a supported text-run
  formula. Enter new LaTeX and choose a size that fits the original box. The
  editor refuses mixed prose, unsupported graphics such as fraction rules,
  and replacements that would change surrounding content.
- **Refused by name, with the reason shown in the box and the source kept:**
  malformed LaTeX (syntax error), notation the renderer does not support,
  symbols missing from its math fonts, sources over 16 KiB, and output over
  the drawing limit. Chemistry commands (`\ce`, `\pu`) are not supported.
  Formula sources are not searchable.

### Organize

- **Pages:** rotate, reorder and delete.
- **Closing a tab:** VS Code asks whether to save when the PDF has changes, also
  ones you have not applied yet. **Save** applies them first and writes a copy; if
  that is not possible, it says why and the tab stays open. With VS Code's Auto
  Save on, changes that are not applied are not asked about.
- **Recover drafts:** unsaved edits are kept in extension-owned storage and
  offered again after a restart or worker crash; individual drafts can be
  discarded. Power-loss durability is not guaranteed.

### Privacy and storage

- **Redact**, in the **Edit** tab, removes the selected text for good and draws a
  black box. With nothing selected, drag a box over anything else that should go:
  the text, images and drawings inside it are removed. On a scanned page
  only the covered part of the picture is blacked out; check the result there,
  because the hidden text of a scan rarely lies exactly on the picture. A comment
  or drawn note that touches the box goes with it. The edit is refused when the
  editor cannot verify the removal, for example when a drawing, gradient or pattern
  reaches under the text, or on pages with vertical text. Bookmarks, the title and other pages
  are not searched for the same words.
- **Clear document details**, in **Organize**, removes the title, author, keywords
  and other details stored in the file.

Both change the working copy; export it to save the result.

In **Organize**, review and remove obsolete recovery data from ended sessions.
Active drafts remain available.

Merging and splitting documents, signing, OCR, XFA, PDF/A, version comparison,
XFDF, Office export, print layouts, measurements and two-page reading are outside
the current feature set.

### Known limits

- Two separate entries set closely under each other, as in a contents list, can
  be read as one paragraph, so a longer first entry may pull up the next one.
- The gap around a minus or `≥` can become slightly uneven when its row is
  filled again.
- In a narrow box or a slide title, a longer word can start another row.

## Settings

| Setting | Default | What it does |
| --- | --- | --- |
| `dataFileViewer.previewFirstTableOnOpen` | `true` | Preview the first table as soon as a file opens. |
| `dataFileViewer.maxResultRows` | `0` | Optional result row cap. |
| `dataFileViewer.queryMemoryMB` | `0` | Optional memory budget shared by up to four open files. |
| `dataFileViewer.queryThreads` | `0` | Cores per query; 0 = all available cores. |
| `dataFileViewer.queryTimeoutSeconds` | `0` | Seconds a query may run; 0 = no limit. |
| `dataFileViewer.chartMaxPoints` | `200000` | Most points drawn exactly; above it number and date axes are reduced. |
| `dataFileViewer.diffRowThreshold` | `50000` | Above this many rows, automatic backup diff highlighting waits for **Diff anyway**. |
| `dataFileViewer.sheetTables` | `grid` | Table detection inside worksheets: `grid` (blank rows and columns), `rows` (blank rows only) or `off`. |
| `dataFileViewer.nullText` | `#VALUE!`, `#REF!`, `#DIV/0!`, `#NAME?`, `#NUM!`, `#NULL!`, `#N/A`, `N/A`, `NA` | Cell texts read as "no value", only where every other value in the column is numeric; `[]` keeps them literal. The file is not rewritten. |
| `dataFileViewer.numberLocale` | `auto` | Decimal convention for CSV files; `auto` samples the file and leaves ambiguous columns as text. |
| `dataFileViewer.liveRefreshIntervalMs` | `2000` | Default Live refresh interval when the file gives no hint. |
| `dataFileViewer.hotFilePatterns` | `{base}.sqlite`, `{base}_hot.sqlite` | File-name patterns for the hot half of a hot/cold pair. |
| `dataFileViewer.debugLiveRefresh` | `false` | Log Live refresh internals to an output channel. |
| `dataFileViewer.formulaEditing` | `false` | Show the PDF Insert Formula and Edit Formula tools and accept formula requests; reopen a PDF after changing it. |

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

## Status and plans

1. **Windows** is next.
2. **The VS Code Marketplace** follows Windows. Until then, releases are on GitHub.

Linux and Intel Macs are not planned. Data export formats wait for a separate
rewrite of the export code.

## Development and packaging

Rules every change follows:

- An original PDF is never written. Edits go through the undo history and a
  verified copy that is read back.
- An edit that cannot be done correctly is refused with a named reason. A wrong
  result that was accepted is a bug, whatever the test counts say.
- One extension, DuckDB included, working offline with nothing to install.
- Before a release, the source, its history and the exact VSIX are searched for
  keys and private files. The VSIX that was tested is the one published.

Use the pinned Rust toolchain and Node 22 or newer. Native workers and PDF
assets must be available; the build verifies every PDF asset against
`native/pdf-mvp-assets.json` and refuses missing or changed ones. An explicit
`DFV_PDF_BUNDLE` must provide its own complete hash manifest.

```sh
npm ci
npm run build           # esbuild -> dist/
npm run watch           # rebuild on change
npm run typecheck       # tsc --noEmit
npm test                # unit tests
npm run test:security   # SQL containment, message boundary, trust, edit integrity
npm run test:browser    # webview DOM in Chrome (Playwright)
npm run test:pdf-ui     # PDF layers in the browser
npm run test:host       # the packaged VSIX in an isolated VS Code host
npm run test:resources  # deadlines, archive bombs, large results (slow)
npm run test:fuzz -- --seed 12345 --runs 20000
npm run test:package    # check the newest VSIX against its file inventory
npm run test:release -- /absolute/path/to/candidate.vsix
cargo test --manifest-path native/Cargo.toml --offline --locked --release --workspace
DFV_VSIX=<vsix> node test/vsix_smoke/phase1.mjs   # data workflows in a disposable VS Code profile
scripts/stage-vsix.sh build-workers
scripts/stage-vsix.sh build-pdf          # rebuild the pinned PDF engine and compare it with the manifest
scripts/stage-vsix.sh package /absolute/path/data-file-viewer-1.0.16-darwin-arm64.vsix
```

For source changes, run the focused unit, browser, or native tests for the
affected workflow. For every macOS release candidate, run `npm run test:release`
against the exact VSIX proposed for distribution, with VS Code installed and
the table and PDF smoke-test tools available in `myproject`. The command checks
native host behavior, table save and reopen, filtered and sorted edits in CSV
and SQLite, large-result scrolling, worker recovery, and PDF backup, geometry,
forms and redaction in isolated profiles.
Record the VSIX SHA-256 and the result of each suite. A failing or skipped suite
leaves the release check incomplete. Check other supported platforms separately.

The source of the PDF engine is in
[native-pdf](https://github.com/cenkeryildiz/data-file-viewer/tree/main/native-pdf),
with its own build instructions. It is built on
[pdfcraft](https://github.com/storytold/pdfcraft).

The PDF engine is pinned in one place: `engine.commit` in
`native/pdf-mvp-assets.json`. To move to another engine commit run
`scripts/stage-vsix.sh build-pdf <commit> --repin`; it builds that commit,
rewrites the worker's size and hash, the engine-built UI transport and licence
files and the PDF notices, and leaves the viewer-owned `web/static` files alone.

Tests use synthetic files, local listeners and throwaway profiles only; resource
suites deliberately use significant CPU and memory, and independent readers
(Conda `myproject`) are development dependencies only. The staging commands
install and publish nothing. A package contains the table and MAT workers, the
exact pinned PDF runtime and the licences, and excludes tests, source maps,
private configuration, credentials, caches and build directories.

## License

MIT. Third-party licences and notices for the bundled Rust crates, fonts and
math data are included in the package.
