# img2omezarr

`img2omezarr` converts microscopy image files to OME-Zarr. It has both a command line user interface and a GUI aimed to make it easy
for regular users to upload their data to OME-Zarr.

**Testing needed; work in progress**

## Build

```sh
cargo build -p img2omezarr --features cli --bin img2omezarr
```

## Benchmarks

Performance benchmarks are documented in [docs/benchmarks.md](docs/benchmarks.md).

## Validation And Compatibility

NGFF version support is documented in [docs/ngff-support.md](docs/ngff-support.md).
Pyramid sampling coordinates and existing-data compatibility are documented in [docs/pyramid-coordinates.md](docs/pyramid-coordinates.md).
The real-world fixture matrix is tracked in [docs/validation.md](docs/validation.md).

## CLI Usage

```sh
img2omezarr convert INPUT OUTPUT.ome.zarr
img2omezarr batch --output-dir OUT INPUT...
img2omezarr set-positions --overlap 120,120 --grid-unit voxel TILE.ome.zarr...
img2omezarr set-positions --from-originals RAW_DIR TILE.ome.zarr...
```

Endrov OST 3.x recordings (`*.ost.zip` or an `.ost/` directory, e.g. the
BioImage Archive S-BIAD191 C. elegans embryo movies) are converted natively,
one multiscale image per channel with every frame's timestamp and exposure; see
[docs/ost.md](docs/ost.md) for the layout and why.

Tiles get their stage position as a level-0 `translation`, from a
`--positions` table, a grid read from the names, a format's own metadata
(LaVision UltraMicroscope), or the reader's OME metadata; see
[docs/tile-positions.md](docs/tile-positions.md). `set-positions` writes them
into existing OME-Zarr images without touching chunk data, reading the
original files when given them.

`--workers` defaults to all available CPU cores and is a total budget shared
across input jobs. A single dataset also uses this budget: one producer owns
the stateful Bio-Formats reader, while chunk workers downsample, compress and
write detached buffers. A bounded queue limits prefetched chunks. Each task
owns a separate Zarr chunk; rendering statistics remain deterministic across
worker counts. Use `--workers 1` for serial converter scheduling. Reader I/O and
decoding remain serialized until the reader API offers independent handles.

Stored pyramids are reused by default (`--source-pyramid reuse`): a source's
own resolution levels (Imaris `ResolutionLevel`s, pyramidal TIFF, ...) are
copied, not recomputed, and only coarser levels it lacks are generated. Each
level's scale is `extent / size` and its translation the first voxel centre
([docs/pyramid-coordinates.md](docs/pyramid-coordinates.md)). Level zero and
stored levels keep the source's chunk shape when it is known and between
16 KiB and 64 MiB (`--no-source-chunks` turns this off). `--source-pyramid
generate` computes every level from level zero.

Imaris `.ims` files are read natively (HDF5 through `hdf5-pure-rust`, whole
native chunks at a time, the valid `ImageSize` crop of each level, the
`DataSetInfo` attributes kept as `imaris_source`); `--reader bioformats`
uses Bio-Formats instead.

`--verify` decodes every chunk again through zarrs right after it is written,
compares it with the source samples and fails on any difference. It writes a
`conversion.json` receipt into the store: the source path and identity (size,
mtime, inode), each level/time/channel's voxel count and sha256 digests of the
source and output samples in chunk order, the levels as written, the tool
version and the elapsed time. It works for every input format.

Run `img2omezarr --help` for the full CLI options.

## GUI S3 Profiles

The GUI can save S3 profiles between runs. Profile metadata is written to the
platform config directory. Access keys are stored separately in
`credentials.toml` in the same app config directory, not in the main settings
file.

Build the GUI with S3 support:

```sh
cargo run -p img2omezarr-gui --features upload-s3
```

Select `s3` as the upload target, enter a profile name, bucket, prefix, region,
endpoint, and credentials, then press `Save`.

General GUI settings are persisted between runs. S3 profile metadata is stored
with those settings, but access keys are written only to the separate
credentials file. On Unix, the GUI writes that file with owner read/write
permissions.

## Screenshots

![img2omezarr GUI](docs/screenshots/gui-main.svg)

## License

This code is under MIT. But note that some libraries it depends on are GPL.
