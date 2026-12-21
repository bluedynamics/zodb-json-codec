# Changelog

<!-- The documentation page `docs/sources/reference/changelog.md` includes
     everything below this marker, so this file is the only changelog. -->

<!-- changelog-start -->

## 1.8.0 (2026-12-21)

- The release workflow builds the macOS wheels again. Since rustc 1.99 the
  PGO-instrumented build segfaulted at exit on macOS in the LLVM runtime's
  value-profile writer when mimalloc was the global allocator, which failed
  every macOS release job since 2026-10-25 and blocked the first 1.8.0
  upload. mimalloc is now the cargo feature `mimalloc`, on by default; the
  macOS profiling build turns it off, and the wheels keep it [#79]

- A `@dt`, `@date` or `@time` string with a multi-byte character where the
  parser cuts the string, as in `{"@time": "défaut 12h"}`, raises
  `ValueError` like any other malformed date string, in `json_to_pickle`,
  `dict_to_pickle` and `encode_zodb_record`. It used to raise a Rust panic
  (`PanicException`), which `except Exception` does not catch. The codec
  writes only ASCII date strings; application data or JSON edited outside
  the codec could hit this [#76]

- `json_to_pickle`, and `dict_to_pickle` and `encode_zodb_record` for values
  under `@reduce`, `@items` or `@newobj` (for example the items of an
  `OrderedDict`), keep a dict that has a marker key next to keys of its own as
  a dict, as the direct dict path already did. They used to read it as the
  marker (a tuple, `date`, `Decimal`, ...) and drop the other keys, or fail
  when the marker value did not parse. Multi-key markers are only `@cls` with
  its companions and `@dt`/`@time` with `@tz`, the forms the codec writes, so
  `json_to_pickle` now also reads `{"@dt": <not a string>, "@tz": ...}` and an
  object with `@cls` and more than five keys as a dict [#74]

- `pytz.utc` on a `datetime` or `time` round-trips as `pytz.utc`; it used to
  come back as `datetime.timezone.utc`, which compares equal but has no
  `.zone`, `.localize()` or `.normalize()`. The JSON keeps the `+00:00` in
  the `@dt`/`@time` string and adds `"@tz": {"pytz": ["UTC"], "name": "UTC"}`,
  which encodes back to `pytz._UTC()` [#67]

  - Queries: `->>'@dt'` and `@>` containment work as before. Comparing or
    grouping by the whole marker object (`state->'start'`) does not: the same
    instant has no `@tz` in rows written by earlier releases.
  - Existing rows: JSON written by earlier releases has no marker and still
    decodes to `datetime.timezone.utc`. Convert such records again from the
    source pickles, or, where there are none, let the application set
    `pytz.utc` on the fields it knows to need it.
  - Downgrade: 1.7.0 reads the new `@dt` form as `pytz.utc`, but its
    `dict_to_pickle` and `encode_zodb_record` turn the new `@time` form into a
    plain dict, see [#70].

- `dict_to_pickle` and `encode_zodb_record` encode a `time` with a pytz or
  zoneinfo zone (`{"@time": ..., "@tz": ...}`) as a `time`; they used to
  write it as a plain dict. The JSON readers were not affected [#70]

- `dict_to_pickle` and `encode_zodb_record` keep a two-key dict that has
  `@dt` and a key other than `@tz` as a dict. They used to read it as a
  `datetime` and drop the other key, or fail if the `@dt` value was not a
  date. The codec never writes this shape, but application data can [#70]

- CI tests Python 3.15 against the final release instead of allowing
  pre-releases. 3.15 support and wheels shipped in 1.7.0.
- The `test` extra installs `tzdata`, so the `zoneinfo` tests no longer
  depend on the time zone database of the machine. The CI runner lacks the
  `US/Eastern` zone, which failed two tests.
- The documentation moved to https://zodb-json-codec.cloudbrine.org/.
  Old addresses redirect there.
  The pages no longer load fonts or scripts from other servers.
- The documentation, the README and the package description carry the product name Cloudbrine Database Codec.
  The package name stays `zodb-json-codec`.
- Docs: the changelog page of the documentation site includes this file
  instead of carrying a copy of it, so the published changelog cannot fall
  behind again (it still showed 1.6.0 as unreleased); the site's version
  comes from `Cargo.toml`, and the docs workflow redeploys when `CHANGES.md`
  or `Cargo.toml` changes, which a release commit does [#63]

## 1.7.0 (2026-10-01)

- `NEWOBJ_EX` (protocol 4, `__getnewargs_ex__` with keyword arguments)
  decodes to the `copyreg.__newobj_ex__` reduce form, the one CPython's own
  `__reduce_ex__` returns, so it re-encodes as a protocol 3 `REDUCE` that
  loads to an equal object, with or without `BUILD` state; it used to produce
  a pickle CPython rejects (`NEWOBJ args argument must be a tuple`). JSON
  written by earlier releases for such objects (`@args`/`@kwargs` under
  `args`, with or without a `newobj` key, or nested in an instance state)
  encodes the same way [#35]

- Instances that a pickler wrote as `REDUCE(cls, ()) + BUILD` (a `__reduce__`
  returning the class with empty arguments, for example `OrderedDict`
  subclasses with a `__dict__`) re-encode as `REDUCE` again, so `__init__`
  runs on unpickling as it did for the original pickle; they used to come
  back as `NEWOBJ`. The JSON carries `"@newobj": false` next to `@cls`/`@s`
  for such instances; absent means `NEWOBJ`, so stored data is unaffected.
  The Python-dict readers now recognise instance dicts of five keys
  (`@cls`, `@s`, `@newobj`, `@items`, `@appends`), and every reader rejects
  `@newobj`, `@items` or `@appends` on a bare class reference without `@s`
  (the JSON reader used to drop them silently) [#32]
- Decoder: `POP_MARK` is handled and `POP` with nothing above the last `MARK`
  discards the mark, as in CPython. Picklers write `POP_MARK` for a recursive
  tuple of four or more elements at every binary protocol, protocol 3
  included, and for any recursive tuple at protocol 1; protocol 0 writes
  `POP`s instead. Such records used to raise `unknown pickle opcode` or
  `stack underflow` [#49]

- Decoder: a `GET` of a memo index that was never put raises
  `memo index N not found` (CPython: `Memo value not found at index N`); it
  used to yield `None` when a higher index had been put before, which grows
  the memo with placeholders [#47]

- Docs: journal entry 22 explains the PGO slowdown of the PG JSON path
  (the profile-guided build put the end-of-slice check on the pointer step of
  the string loop) and the performance page is re-measured with the fixed
  writer, where the PGO build is the fastest on the storage path [#52]

- PG JSON writer: strings are scanned eight bytes at a time with a SWAR mask
  of the bytes that need escaping (below 0x20, `"`, `\`), so clean runs are
  copied whole and each escape is reached directly. The byte loop it replaces
  was compiled up to 1.8x slower for long strings in PGO builds, which made
  the release wheels slower than a plain build on the storage path (P95 17 to
  45% on the sample database, depending on the profile); the new scan is no
  slower anywhere and faster on long strings in every build. Output is
  unchanged [#52]

- Docs: the round-trip claim now says what holds (an equal object, not
  identical bytes) and lists what differs; the tutorial example is run by a
  test; the architecture page names `decode_zodb_record_for_pg_json` as the
  storage path [#27]

- Docs: the performance page is re-measured on 1.7.0 against CPython pickle,
  v1.5.0 and 1.6.1, with and without PGO, one session, build and protocol
  stated once for every table; the journal's cumulative table follows [#27]

- Release wheels: the PGO profile now includes the PG JSON path
  (`bench.py pg-compare`), which the profile used to leave out [#52]

- Require Python 3.12 or newer: wheels and CI for 3.10 and 3.11 are dropped.
  3.10 reaches end of life on 2026-10-04, and on 3.10/3.11 the cyclic garbage
  collector can run finalizers inside any GC-tracked allocation, a class of
  re-entrancy the extension no longer has to consider; Python 3.15 wheels and
  CI are added (PyO3 0.29) [#41]

- Protocol 0 text opcodes decode like CPython: `STRING` unescapes the bytes repr
  (`\'`, `\xNN`, octal, ...; it used to keep the backslashes) and requires the
  quotes, `UNICODE` is read as raw-unicode-escape (Latin-1 bytes plus `\uXXXX`;
  non-ASCII used to raise `InvalidUtf8` and `\u` escapes stayed literal); lone
  surrogate escapes are rejected, like invalid UTF-8 on the `BINUNICODE` path
  [#25]

- Anonymous instances (`@inst`) round-trip: `BUILD` after a `REDUCE`/`NEWOBJ`
  whose callable is not a global now decodes to `@reduce` with `state` and
  re-encodes faithfully; `@inst` written by earlier releases (`@callable`,
  `@args`, `@state`) and `BUILD` on a non-instance (`@obj`, `@state`) are read
  by all encoder paths, which used to write them back as a plain dict or as a
  `GLOBAL` with empty module and name [#25]

- `encode_zodb_record` no longer panics with `already borrowed` if it is
  re-entered on the same thread while an encode is running: the thread-local
  buffer and class cache fall back to a fresh local one for the inner call
  [#25]

- Decode performance: `LONG1` integers of up to 8 bytes are sign-extended into
  an `i64` directly instead of going through `BigInt` (a record of 2,500 such
  ints decodes 17% faster; the sample database has none) [#26]

- PG JSON performance: persistent references (hex oid and class path), bytes,
  `@ns` strings and keys and `@pkl` are written straight into the output
  buffer instead of through temporary strings (PG JSON pipeline median 17.1 to
  16.4 µs on the sample database, which has 9 references and 12 bytes values
  per record) [#26]

- Decode performance: the decoder keeps one value stack with mark positions
  instead of swapping in a fresh stack (three vectors) at every `MARK`, builds
  dict pairs straight from the closed frame, and reuses its bookkeeping
  vectors per thread across records (vectors that grew past 65,536 entries are
  released instead). Small and nested records decode 15 to 20% faster; a
  1,000-key dict decodes in the Rust core in 97 µs instead of 110 µs. Two
  malformed shapes that used to be accepted now raise like CPython: a `TUPLE`,
  `LIST`, `DICT` or `SETITEMS` without a `MARK` (the whole stack used to be
  taken), and more than 1000 open marks; a second pickle in a record no longer
  inherits an open mark from the first [#26]

- Build: `lto = "fat"` for release builds (FileStorage decode 3% and
  large_flat_dict decode 10% faster than thin LTO, extension 7% smaller,
  release compile takes longer) [#26]

- Decode performance: memo puts that no later `GET`/`BINGET` reads are skipped
  after a pre-scan of the opcode stream. The 1.6.0 memo fix deep-copied every
  container into the memo once per nesting level (typical records decoded 30
  to 55% slower than 1.5.0, deeply nested ones 3.5x slower, and nobody
  re-measured); shared references keep the 1.6.0 behaviour [#22]

- Fix `encode_zodb_record` raising `TypeError` on records that hold ZODB weakref
  (`['w', ...]`) or multi-database (`['m', ...]`, `['n', ...]`) persistent ids;
  the compact `["oid", "module.Class"]` form is now only recognized when both
  elements are strings, all other forms are encoded generically. `refs` now
  includes bare-oid references (classes with `__getnewargs__`) like
  `ZODB.serialize.referencesf` does. Compact refs are validated (8-byte oid,
  class path string). Note for zodb-pgjsonb: rows stored by earlier codec
  versions that contain bare-oid references have an incomplete `refs` column
  until they are rewritten; recompute `refs` before the first pack if such
  classes exist in the database [#17]

- Fix constructor arguments being lost on round trip: objects pickled with
  `NEWOBJ` and non-empty `__getnewargs__` (with or without state) are
  re-emitted with their args and as `NEWOBJ`, objects pickled with
  `REDUCE(cls, args)` followed by `BUILD` keep both; `@reduce` gained the
  additive keys `newobj` and `state`. Class pickles that carry `newargs`
  now raise (naming the class) instead of silently dropping them, and ZODB's
  `(klass, None)` class tuple form is read correctly. Records written before
  this release for stateless `NEWOBJ` objects carry no `newobj` key and keep
  being re-emitted as `REDUCE`; the stored shape cannot tell the two apart [#12]

- Performance: the PG JSON writer's thread-local buffer now really keeps its
  capacity between calls (it was emptied on every return), integers are
  formatted with `itoa`, JSON escaping copies runs of safe bytes instead of
  going character by character once an escape is present, `encode_zodb_record`
  builds its result without an intermediate copy, and the class pickle cache
  is bounded (32 entries, move-to-front) instead of growing without limit
  and being scanned linearly on every encode. PG JSON pipeline median on the
  sample database 39.8 to 35.5 µs, a 10 KB rich-text record 30 to 19 µs; both
  thread-local output buffers are released after a record larger than 4 MiB [#23]

- Performance: mimalloc is the Rust-side global allocator (Python objects keep
  using pymalloc). Decode is allocation-bound, so medium and large records
  decode 20 to 50% faster (FileStorage decode 38.8 to 22.2 µs per record, PG
  JSON pipeline median 39.3 to 20.7 µs), small ones 0 to 10%, encode 0 to 14%.
  The wheel grows by about 170 KB and building from source needs a C compiler.
  Peak RSS on very large records is up to twice glibc's and freed pages are
  released lazily (`MIMALLOC_PURGE_DELAY`), and mimalloc has no fork handlers;
  see the performance page [#24]

- Fix data loss for dict/list subclasses (`OrderedDict`, `defaultdict`, `deque`,
  and user subclasses): the Python-dict decode path now emits their
  `items`/`appends` (`@items`/`@appends` for instances) and both encoder paths
  read them back; the `PickleValue` encoder emits items before `BUILD` like
  CPython [#16]

- Encoder input robustness: Python ints beyond the i64 range now encode as
  `LONG1`/`LONG4` (they used to raise `OverflowError`); objects the encoder does
  not understand (bytes, tuples, sets, datetimes, arbitrary instances) raise
  `TypeError` naming the type instead of being silently pickled as their
  `str()`; dicts with non-string keys (int, float, bool, `None`) no longer
  raise `TypeError` on the `PickleValue` path and for single-key dicts [#20]

- NUL bytes survive the PostgreSQL round trip through the codec alone: the
  `{"@ns": base64}` value marker and the `"@ns:base64"` key form written by the
  PG decode paths are now restored by `encode_zodb_record` and `json_to_pickle`
  (malformed markers raise `ValueError`), and `decode_zodb_record_for_pg` no
  longer raises `TypeError` on dict keys with NUL bytes. Keys that genuinely
  start with `@ns:` are escaped by every decode path so they round-trip too.
  zodb-pgjsonb can drop its Python-side `_unsanitize_from_pg` walk once it
  requires this release [#18]

- Commit `Cargo.lock` so all builds, including the PGO release builds, use the
  same dependency versions; document the benchmark-against-the-previous-release
  step and the lockfile policy in `RELEASE.md` (wheel table now lists Python
  3.14, which the release workflow already builds) [#21]

- Bump PyO3 to 0.29 (fixes Dependabot advisories GHSA-36hh-v3qg-5jq4 and
  GHSA-chgr-c6px-7xpp; neither API was used by the codec). PyO3 0.29 drops
  free-threaded Python 3.13t, which the wheels never targeted; 3.10 to 3.14
  stay supported [#31]

- Nesting depth is bounded everywhere: the decoder refuses pickles that would
  build values nested deeper than 1000 levels (they used to crash the
  interpreter when the value was dropped), and `encode_zodb_record` /
  `dict_to_pickle` refuse Python input nested deeper than 1000 levels (they
  used to overflow the stack); both raise `ValueError`. The bound assumes the
  platform's default thread stack (8 MiB on glibc); threads created with a
  much smaller `threading.stack_size()` can still overflow on deep input, see
  #40. The encoder guard costs about a third on the `deep_nesting` encode
  micro-benchmark (1.3 to 1.8 us for 100 levels) and nothing measurable on
  the other categories or the FileStorage sample [#19]

- Lower ruff's C901 max-complexity threshold from 15 to 13 as part of the
  ecosystem-wide complexity ratchet. The code base passes as-is.

- Enable ruff's cyclomatic-complexity check (`C901`, mccabe) with
  `max-complexity = 15`. `python/` and `tests/` pass as-is; `benchmarks/`
  is exempted via per-file-ignores (CLI harness code, legitimately
  branchy). The repo had no explicit ruff config before, so the lint rule
  selection is now pinned in `pyproject.toml` (classic ruff defaults plus
  `C901`) and Markdown files are excluded from `ruff format`, keeping
  results stable across ruff releases.

- Add `cdk8s-plone` to the ecosystem navigation dropdown in the docs.

- Add `cloud-vinyl` and `plone.observability` to the ecosystem navigation
  dropdown in the docs.

- Fix Python 3.10 incompatibility in the test suite: replace the
  Python 3.11+ `datetime.UTC` import with `timezone.utc` in
  `tests/test_pg_json.py` and `tests/test_known_types.py` [#10]

## 1.6.1 (2026-02-27)

- CRITICAL Linux!
  The 1.6.0 build failed for Linux and wheels were not uploaded!

## 1.6.0 (2026-02-27)

- CRITICAL!
  Fix shared reference data loss in pickle memo for mutable containers:
  BINPUT stored empty snapshot before SETITEMS/APPENDS populated the
  container, causing BINGET to return stale empty values [#18]
- Optimize memo sync with lazy dirty flags: mark memo entries as stale
  after mutations, resolve only on BINGET read or stack pop (eliminates
  unnecessary clones for memo entries never re-read)
  Correction (1.7.0): the lazy variant still cloned every dirty container
  into the memo when it left the stack, once per nesting level; see the #22
  entry above.
- Clean up dead code and compiler warnings: gate test-only functions with
  `#[cfg(test)]`, prefix unused variables, convert doc comments on macros
  to regular comments

## 1.5.0 (2026-02-25)

- Direct PickleValue → JSON string writer (`json_writer.rs`), bypassing
  all `serde_json::Value` intermediate allocations (PG path 1.3-3.3x
  faster than dict + `json.dumps()`)
- Direct known-type encoding for datetime, date, time, timedelta, and
  Decimal — writes pickle opcodes inline, skipping PickleValue intermediate
- Thread-local buffer reuse for both encode and JSON writer paths
- Thread-local class pickle cache per (module, name) pair — single memcpy
  replaces 7 opcode writes for ~99.6% of records
- O(1) `@cls` hash lookup replaces O(n) key scan for marker detection
- Direct i64 LONG1 encoding (eliminates BigInt heap allocation)
- Profile-guided optimization (PGO) support with real FileStorage +
  synthetic data profiling (adds 5-15%)

### Performance (PGO build, vs CPython pickle)

- Encode: 1.7-9.2x faster (synthetic), 3-5x faster (real FileStorage)
- Decode: 1.0-2.3x faster (synthetic), near parity on real-world data
- PG JSON path: 1.4x faster at median on 1,692 real ZODB records
- Full codec overhead: ~28 µs per object (both directions)

## 1.4.0 (2026-02-24)

- Add `decode_zodb_record_for_pg_json()` — converts ZODB pickle records
  directly to a JSON string entirely in Rust with the GIL released,
  eliminating the intermediate Python dict + `json.dumps()` step
  (1.3x faster full pipeline on real-world data)
- Enable thin LTO (`lto = "thin"`) and single codegen unit
  (`codegen-units = 1`) in Cargo release profile for 6-9% faster
  decode/encode

## 1.3.0 (2026-02-24)

- Fix SETITEMS/SETITEM/APPENDS/APPEND on dict/list subclasses (OrderedDict,
  defaultdict, deque, etc.) — previously crashed with
  `ValueError: SETITEMS on non-dict` [#5]
- Box Instance variant as `Instance(Box<InstanceData>)`, reducing PickleValue
  enum from 56 to 48 bytes (-13% weighted benchmark improvement)

## 1.2.2 (2026-02-22)

Security review fixes (addresses #3):

- **CODEC-C1:** Validate non-negative length in LONG4 and BINSTRING opcodes.
- **CODEC-C2:** Cap memo size at 100,000 entries to prevent OOM via LONG_BINPUT.
- **CODEC-H1:** Add recursion depth limit (1,000) to encoder and PyObject converter.
- **CODEC-H2:** Pre-scan dict keys to avoid quadratic re-processing of mixed-key dicts.
- **CODEC-M1:** Limit LONG opcode text representation to 10,000 characters.
- **CODEC-M2:** Reject odd-length item lists in BTree bucket `format_flat_data()`.
- **CODEC-M3:** Cap BINUNICODE8/BINBYTES8 length at 256 MB before allocation.

## 1.2.1 (2026-02-17)

- Fix shared reference data loss: update memo after BUILD [#2]

## 1.2.0 (2026-02-10)

- Release GIL during pure-Rust pickle decoding phases, allowing other
  Python threads to run during the CPU-bound parse
- Add `decode_zodb_record_for_pg` for single-pass PG optimization
  (combines decode + ref extraction + null-byte sanitization)

## 1.1.0

- Add builds for Python 3.14

## 1.0.0

### Features

- Pickle protocol 2-3 support (ZODB standard), partial protocol 4 support
- ZODB two-pickle record format with shared memo between class and state pickles
- Compact JSON markers for Python types without direct JSON equivalents:
  `@t` (tuple), `@b` (bytes), `@set`, `@fset`, `@dt` (datetime), `@date`,
  `@time`, `@td` (timedelta), `@dec` (Decimal), `@uuid`, `@ref` (persistent ref)
- Known type handlers for datetime (with full timezone support), date, time,
  timedelta, Decimal, UUID, set, frozenset
- BTree support: flattened JSON with `@kv`, `@ks`, `@children`, `@first`, `@next` markers
- Escape hatch: unknown types safely encoded as `@pkl` (base64 pickle fragment)
- Full roundtrip fidelity: encode to JSON and decode back produces identical pickle bytes
- Direct PickleValue to PyObject conversion (bypasses serde_json intermediate layer)
- Direct PyObject to pickle bytes encoder (bypasses PickleValue AST for encode)
- Python 3.10-3.14 support, wheels for Linux/macOS/Windows

### Performance (release build)

- Decode: up to 1.8x faster than CPython pickle, 1.3x typical ZODB
- Encode: up to 7.0x faster than CPython pickle, 4.0x typical ZODB
- On real Plone 6 database (8,400+ records): 1.3x faster decode (median),
  18.7x faster mean; 3.5x faster encode, 0 errors across 182 distinct types
