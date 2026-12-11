# Gridcraft workbook readers

Unmodified `src/` and crate manifests for core, formula, model and xlsx from
https://github.com/storytold/gridcraft at
`c30fa3f1cf324603f3bfc0171689b1d4083b40e5` (0.8.0).
The root workspace manifest selects only this four-crate dependency closure;
no application, rendering, calculation engine or GUI dependency is included.
Dual licensed MIT OR Apache-2.0; upstream licence files are alongside this file.

Used for bounded read-only XLSB/ODS/XLS values and AES-encrypted OOXML reading.
Upstream Agile decryption does not verify `dataIntegrity` HMAC; the password
prompt and successful-open warning disclose this limitation. Unsupported
schemes are refused. Passwords and decrypted packages remain in memory only.

The existing XLSX reader remains responsible for ordinary XLSX editing.
Readers can return warnings about skipped or repaired input; the DFV adapter
accepts only the XLSB/ODS standard data-only notice; every other warning
refuses the import rather than claiming an exact complete read.

Source implementation only: build, tests, independent readback and final
package/latency/memory comparison are deferred to the combined regression pass.
