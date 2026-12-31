# DR-16: read the viewer-edited files with R's DuckDB and compare them with the reference values.
# Usage: LANG=en_US.UTF-8 LC_ALL=en_US.UTF-8 Rscript --vanilla r_readback.R edited.parquet edited.duckdb
suppressPackageStartupMessages(library(DBI))
files <- commandArgs(trailingOnly = TRUE)
stopifnot(length(files) > 0)
expected <- data.frame(
  id = 1:3,
  name = c("alpha", "BETA \u0130", "gamma"),
  day = as.Date(c("2026-01-15", NA, "2026-03-31")),
  score = c(10.5, 20.25, NA)
)
for (file in files) {
  parquet <- grepl("\\.parquet$", file)
  con <- dbConnect(duckdb::duckdb(), dbdir = if (parquet) ":memory:" else file, read_only = !parquet)
  from <- if (parquet) paste0("read_parquet(", dbQuoteString(con, file), ")") else "items"
  got <- dbGetQuery(con, paste("select * from", from, "order by id"))
  types <- dbGetQuery(con, paste("describe select * from", from))$column_type
  dbDisconnect(con, shutdown = TRUE)
  stopifnot(
    identical(types, c("INTEGER", "VARCHAR", "DATE", "DOUBLE")),
    inherits(got$day, "Date"),
    isTRUE(all.equal(got, expected, tolerance = 0))
  )
}
cat("R duckdb", as.character(packageVersion("duckdb")), "matched", length(files), "file(s)\n")
