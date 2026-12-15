# vortex-archive

A mock-up of [Vortex](https://github.com/vortex-data/vortex) as a file archive format, with a
`tar`-like CLI called `var`.

An archive is one Vortex file holding one table with a fixed schema, one row per entry:

| column     | type   | contents                                                          | encoding                              |
|------------|--------|-------------------------------------------------------------------|---------------------------------------|
| `path`     | utf8   | relative path, as given on the command line                       | FSST                                  |
| `uid`      | u32    | numeric owner                                                     | dictionary, run-end encoded codes     |
| `mode`     | utf8   | full `st_mode` in octal, e.g. `100644`, `040755`, `120777`        | dictionary, FSST encoded values       |
| `contents` | binary | file bytes; link target for a symlink; empty for a directory      | Zstd                                  |

The encodings are hard-wired per column in [src/strategy.rs](src/strategy.rs). Nothing is
sampled and no scheme is chosen at write time: the Vortex sampling compressor is not used at all.

`mode` stores the whole `st_mode`, so the file type (regular, directory, symlink) rides along
in the same column as the permission bits and the schema needs nothing else to describe a tree.

## Usage

```bash
cargo build --release
```

```text
var -cf archive.var dir/ file        create
var -xf archive.var [-C dest]        extract everything
var -xf archive.var dir/sub file     extract only these members (and anything beneath them)
var -tf archive.var                  list
```

`-v` lists entries as they are processed, and the dashless form (`var cvf archive.var dir`)
works too. `--level` sets the Zstd level (default 3) and `--block-size` the target uncompressed
bytes of file contents per block (default 1 MiB).

## How it is laid out

* The writer walks the tree in sorted order and cuts a batch whenever the next file would push
  the batch's contents past the block size. Each batch of `contents` becomes one Zstd frame in
  one segment. A file bigger than a block gets a block to itself.
* `path`, `uid` and `mode` are regrouped into chunks of 65,536 rows before compression, so
  they stay small and are stored together.
* Listing reads only the `path` column. Extracting named members reads the `path` column to
  find their rows, then fetches and decompresses only the `contents` blocks holding those rows.
* Blocks are compressed in parallel on write and decoded and written to disk in parallel on
  extract.

## Benchmarks

`bench/bench.py DIR` archives a tree with `tar -cf` (no compression), `tar -czf` and `var -cf`
and times all three. Each timing is a fresh process (so it includes start-up and opening the
archive), the number shown is the median wall time, and every extraction is diffed against the
source tree. The page cache is warm throughout.

Apple M5 Pro (15 cores), macOS, bsdtar 3.5.3 with zlib, `var` at its defaults (Zstd level 3,
1 MiB blocks). Raw numbers are in [bench/results](bench/results).

### crates-src: 25,019 files, 325 MB

A Cargo registry source directory: many small text files.

| | tar | tar + gzip | var | var vs tar | var vs tar + gzip |
|---|---|---|---|---|---|
| Compression | 2.40 s (135 MB/s, 2.38 s CPU) | 6.37 s (51 MB/s, 6.34 s CPU) | 2.84 s (114 MB/s, 1.51 s CPU) | 1.2x slower | 2.2x faster |
| Full decompression | 4.01 s (81 MB/s, 3.94 s CPU) | 4.04 s (80 MB/s, 3.98 s CPU) | 1.61 s (202 MB/s, 3.60 s CPU) | 2.5x faster | 2.5x faster |
| Extract one file (first) | 96.1 ms | 285.5 ms | 11.9 ms | 8.1x faster | 24.0x faster |
| Extract one file (middle) | 94.8 ms | 285.7 ms | 11.5 ms | 8.3x faster | 24.9x faster |
| Extract one file (last) | 95.7 ms | 285.7 ms | 11.7 ms | 8.2x faster | 24.5x faster |
| File size | 361.1 MB (0.90x) | 62.8 MB (5.17x) | 56.9 MB (5.71x) | 84% smaller | 9% smaller |

### rust-target: 3,705 files, 2,236 MB

A Cargo `target/release` directory: fewer, larger binary files.

| | tar | tar + gzip | var | var vs tar | var vs tar + gzip |
|---|---|---|---|---|---|
| Compression | 1.44 s (1553 MB/s, 1.40 s CPU) | 35.74 s (63 MB/s, 35.59 s CPU) | 1.56 s (1435 MB/s, 4.74 s CPU) | 1.1x slower | 22.9x faster |
| Full decompression | 2.58 s (868 MB/s, 2.49 s CPU) | 2.68 s (835 MB/s, 2.66 s CPU) | 1.82 s (1226 MB/s, 1.96 s CPU) | 1.4x faster | 1.5x faster |
| Extract one file (first) | 71.1 ms | 1640.1 ms | 53.2 ms | 1.3x faster | 30.8x faster |
| Extract one file (middle) | 28.0 ms | 1622.2 ms | 10.4 ms | 2.7x faster | 155.5x faster |
| Extract one file (last) | 28.2 ms | 1619.2 ms | 10.1 ms | 2.8x faster | 159.7x faster |
| File size | 2240.0 MB (1.00x) | 545.6 MB (4.10x) | 488.3 MB (4.58x) | 78% smaller | 10% smaller |

### Reading the numbers

* **Uncompressed tar is the floor for reading and writing the tree.** Creating a `var` archive
  takes 1.1-1.2x as long as a plain `tar -cf`, while producing a file 78-84% smaller. Full
  extraction is faster than plain tar even though `var` has to decompress, because it writes
  files from several threads.
* **Against tar + gzip, this is two changes at once.** `var` differs in codec (Zstd vs gzip)
  and in threading (all cores vs one), as well as in format. The CPU column separates the last
  of these: on rust-target `var` compresses in 4.7 CPU-seconds against 36, so about 8x of the
  23x is the codec and the rest is parallelism. `tar --zstd` would be the baseline that
  isolates the format.
* **Small files are bounded by the filesystem, not by compression.** On crates-src plain tar
  takes 2.4 s just to read the tree, and `var` takes 2.8 s with only 1.5 s of CPU. The walker
  reads files on a single thread; that is the bottleneck there.
* **Selective extraction: tar walks every header.** By default tar keeps scanning after a
  match in case a later entry has the same name, so position does not matter. Uncompressed,
  it can seek over file bodies, so the cost follows the number of entries (95 ms for 25,019,
  28 ms for 3,705); with gzip it has to decompress the whole archive. `var`'s 10-12 ms is
  mostly process start plus decoding the `path` column; the "first" file on rust-target is a
  large one, where the time goes to reading (and for `var`, decompressing) it.
* **Not stored:** mtime, gid, xattrs, hard links, device nodes. tar stores the first two, so
  its archives carry slightly more. Extracted files get the current time.

## Limits of the mock-up

* A file is read fully into memory, and is one row, so a multi-gigabyte file is a
  multi-gigabyte batch. A real format would split large files across rows.
* Paths must be valid UTF-8.
* Ownership is only restored when running as root, as with tar.
* Unix only.
