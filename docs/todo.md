# TODO

- [ ] Bound log growth with size-based rotation in the single `FileSink` worker, including `_fallback.log`. Assume no external rotation or SIGHUP.
  - Add `LoggerFileOutputOptions::with_max_file_bytes(Option<u64>)` (`None` disables rotation), `with_max_backups(usize)`, `LOGGER_FILE_MAX_BYTES`, and `LOGGER_FILE_MAX_BACKUPS`.
  - Count bytes per open file starting from its size on disk. Above the limit, flush, close, rename to `{stem}.<timestamp>.log` with microsecond precision, then reopen.
  - Check for collisions before renaming. Windows can overwrite an existing backup. On rename failure, resume appending and defer the next check.
  - Keep the newest `max_backups` per file. Delete only exact backup matches for that file, never another target's log.
