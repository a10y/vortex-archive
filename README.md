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

`bench/bench.py DIR` archives a tree with `tar -czf` and with `var -cf` and times both. Each
timing is a fresh process (so it includes start-up and opening the archive), the number shown
is the median wall time, and every extraction is diffed against the source tree. The page cache
is warm throughout.

Apple M5 Pro (15 cores), macOS, bsdtar 3.5.3 with zlib, `var` at its defaults (Zstd level 3,
1 MiB blocks). Raw numbers are in [bench/results](bench/results).

### crates-src: 25,019 files, 325 MB

A Cargo registry source directory: many small text files.

| | tar + gzip | var | var vs tar |
|---|---|---|---|
| Compression | 7.34 s (44 MB/s, 7.12 s CPU) | 2.94 s (111 MB/s, 1.81 s CPU) | 2.5x faster |
| Full decompression | 3.95 s (82 MB/s, 3.87 s CPU) | 1.86 s (175 MB/s, 4.02 s CPU) | 2.1x faster |
| Extract one file (first) | 284.5 ms | 12.2 ms | 23.3x faster |
| Extract one file (middle) | 281.6 ms | 12.0 ms | 23.5x faster |
| Extract one file (last) | 290.8 ms | 11.7 ms | 24.8x faster |
| File size | 62.8 MB (5.17x) | 56.9 MB (5.71x) | 9% smaller |

### rust-target: 3,705 files, 2,236 MB

A Cargo `target/release` directory: fewer, larger binary files.

| | tar + gzip | var | var vs tar |
|---|---|---|---|
| Compression | 35.18 s (64 MB/s, 35.08 s CPU) | 1.40 s (1602 MB/s, 4.51 s CPU) | 25.2x faster |
| Full decompression | 3.02 s (739 MB/s, 2.89 s CPU) | 1.91 s (1173 MB/s, 1.97 s CPU) | 1.6x faster |
| Extract one file (first) | 1648.8 ms | 53.5 ms | 30.8x faster |
| Extract one file (middle) | 1650.2 ms | 10.2 ms | 161.9x faster |
| Extract one file (last) | 1634.0 ms | 10.2 ms | 159.9x faster |
| File size | 545.6 MB (4.10x) | 488.3 MB (4.58x) | 10% smaller |

### Reading the numbers

* **This is two changes at once.** `var` differs from the baseline in codec (Zstd vs gzip) and
  in threading (all cores vs one), as well as in format. The CPU column separates the last of
  these: on rust-target `var` compresses in 4.5 CPU-seconds against 35, so about 8x of the 25x
  is the codec and the rest is parallelism. `tar --zstd` would be the baseline that isolates
  the format.
* **Small files are bounded by the filesystem, not by compression.** On crates-src an
  *uncompressed* `tar -cf` takes 2.7 s just to read the tree, and `var` takes 2.9 s with only
  1.8 s of CPU. The walker reads files on a single thread; that is the bottleneck there.
* **Selective extraction is flat for tar because tar reads the whole archive.** By default
  tar keeps scanning after a match in case a later entry has the same name, so position does
  not matter. `var`'s 10-12 ms is mostly process start plus decoding the `path` column; the
  53 ms "first" on rust-target is a large file, where the time goes to decompressing it.
* **Not stored:** mtime, gid, xattrs, hard links, device nodes. tar stores the first two, so
  its archives carry slightly more. Extracted files get the current time.

## Limits of the mock-up

* A file is read fully into memory, and is one row, so a multi-gigabyte file is a
  multi-gigabyte batch. A real format would split large files across rows.
* Paths must be valid UTF-8.
* Ownership is only restored when running as root, as with tar.
* Unix only.
