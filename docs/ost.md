# Endrov OST Recordings

`img2omezarr` converts Endrov OST 3.x recordings, such as the C. elegans 4D
embryo movies of BioImage Archive
[S-BIAD191](https://www.ebi.ac.uk/biostudies/BioImages/studies/S-BIAD191),
without going through Bio-Formats (which has no OST reader).

```sh
img2omezarr convert FR317_070308.ost.zip FR317_070308.ome.zarr
img2omezarr convert PS312_070902.ost/ PS312_070902.ome.zarr
img2omezarr batch --output-dir zarr/ raw/*.ost.zip      # zarr/<name>.ome.zarr
img2omezarr inspect FR317_070308.ost.zip --format markdown
```

An input is recognised by its name (`*.ost.zip`) or, for a directory, by its
`rmd.ostxml`. A zip is read in place, never extracted: zip entries are read
with positioned reads, so every worker decodes from the same archive at once.
The usual settings apply (`--tile-width`, `--tile-height`, `--chunk-depth`,
`--compression`, `--ngff-version`, `--downsampling`, `--target-min-size`,
`--resolutions`, `--workers`, `--no-omero`, `--overwrite`); `--series`,
`--use-existing-resolutions` and the tile-position options do not apply.

## Input

```
<name>.ost/
  rmd.ostxml                           metadata (XML, <ost version="3.3">)
  blob-ch<CHANNEL>/imagecache.txt      Endrov's slice index
  blob-ch<CHANNEL>/<frame:8>/b<z:8>.jpg  one 8-bit slice (also .png/.tif)
  data/                                movies, 4drecspec.txt, ... (not converted)
```

`rmd.ostxml` holds an `imageset` (sample description, tags, ...) whose
`channel` objects each have their own `<data>`: `resX`/`resY`/`resZ`
(micrometres per voxel), binning, exposure, optics, and one `<frame frame="ID">`
per acquired stack with its `timestamp` (Unix seconds), `exposuretime` and
temperatures. A channel's `ostblobid` names its slice directory. Channels can
also hold annotation objects (`nuclineage`, ...).

The slice files are authoritative: a frame is a directory with at least one
slice, and a channel's Z size is one past its largest slice index.
`imagecache.txt` is only compared against them and a disagreement is reported.

## Output Layout

```
<name>.ome.zarr/
  zarr.json      bioformats2raw.layout 3; img2omezarr.ost: recording summary
  OME/zarr.json  "series": ["DIC", "GFP"]
  OST/rmd.ostxml the source metadata, byte for byte
  DIC/           multiscale image (t, c, z, y, x), levels 0, 1, ...
  GFP/           multiscale image (t, c, z, y, x), levels 0, 1, ...
```

Each channel is its own multiscale image, named by its channel id. The
channels of one recording cannot share one array without resampling:

- they have different XY sizes and pixel spacing (GFP is often binned 2x
  relative to DIC),
- different Z counts and spacing (e.g. DIC 70 slices, GFP 35),
- and different frames (e.g. GFP every third DIC frame).

A single `c` axis would require interpolating them onto a common grid, or
padding with fake planes, so every image instead keeps exactly the acquired
voxels and frames. The images are listed as bioformats2raw series, which
OME-Zarr readers that understand collections (and newvolim's directory scan)
expose as separate images; each is also a plain NGFF image that opens on its
own (`<name>.ome.zarr/GFP`). Each image keeps the converter's usual
`(t, c, z, y, x)` axes with one channel, like every other `img2omezarr` output.

### Coordinates

- `x`, `y`, `z` scales are the channel's `resX`, `resY`, `resZ` in
  micrometres; generated levels multiply them by their factors and shift by
  half a block, as for other inputs (`docs/pyramid-coordinates.md`).
- The level-0 spatial translation uses the channel's displacement:
  Endrov world = pixel-corner index x resolution + disp, with `dispXum`/`dispYum`/`dispZum`
  in micrometres (OST 3.3), else the older `dispX`/`dispY`/`dispZ` taken as
  voxels and multiplied by the resolution. Endrov's Java renderer maps integer
  XY coordinates to pixel corners, whereas NGFF integer coordinates are pixel
  centres, so NGFF adds half an XY pixel: `disp + 0.5 * resolution`. Z plane
  `k` is already defined at `dispZ + k * resZ`; no half-Z offset is added at
  level zero. Average-downsampled levels add half of the enlarged footprint.
  This sign and corner/centre convention follow `EvChannel.loadMetadata`,
  `EvStack.setDisplacement`, and Endrov's Java2D image transform, rather than a
  visual centring heuristic. The origin and source remain recorded verbatim in
  `displacement_um`.
- In 0.6 output, `t` is an exact coordinate array of Endrov frame ids. Each
  channel therefore keeps its native, possibly irregular and noncoincident
  acquisition times; no median-step approximation or fabricated frames are
  used. Legacy 0.4/0.5 output retains the regular approximation and the exact
  frame table as provenance.

### Acquired and derived channels

Besides camera channels (DIC, GFP, RFP, ...), recordings that were analysed in
Endrov hold its products as channels too: max projections (`GFPmax`),
expression cubes (`XYZ`, slice directory `blob-chXYZ0`), index maps
(`indX`/`indY`/`indZ`), or a slice directory with no `<channel>` at all
(`imim3d`). They are converted like the others, as separate images, and marked
`"derived": true` with a `derived_reason` (a non-camera sample type such as
float32/int32, a slice directory not named `blob-ch<id>`, or a projection or
index name). Root `images[]` carries the same flag, so a reader can list only
acquired channels.

### Per-frame metadata

`<image>/zarr.json` → `attributes.img2omezarr.ost.frames` is a table of columns
indexed by `t`:

| Column | Content |
| --- | --- |
| `frame` | Endrov frame id of `t` |
| `timestamp` | acquisition wall-clock time, Unix seconds |
| `exposuretime` | exposure (ms) of that stack; needed to compare GFP intensities across frames, since the exposure was adjusted during recording |
| `temperature1`, ... | every other `<frame>` field, as recorded |
| `slices` | number of slice files found for the frame |

A frame without a `<frame>` entry has `null`s; channels whose `<data>` has no
`<frame>` entries at all (both multichannel S-BIAD191 recordings inspected)
have only `frame` and `slices`, and a note says so. The time axis then rests on
the frame ids alone. Next to the table:
`metadata` (the channel's `<data>` values: resolution, binning, objective,
filters, ...), `missing_planes` (`[t, z]` pairs without a slice file, stored as
0), `unreadable_planes` (slices that failed to decode or had another size,
also stored as 0), `slice_formats` and `blob`.

The root group's `attributes.img2omezarr.ost` holds the imageset `<data>`
(sample id, description, tags, ...), a summary of each image, the annotation
objects found (type, id, enclosing objects), and `notes` on inconsistencies.
Annotation contents (lineages) stay in `OST/rmd.ostxml`: they can be megabytes,
and zarr.json is read by every viewer.

XML values become JSON numbers when they parse as numbers (zero-padded ids stay
text). A tag repeated with the same value is kept once; with different values,
as an array. Elements with attributes or children become objects.

## Pixels

Slices are decoded with `zune-jpeg` (JPEG), or `image` (PNG, TIFF), to one
grey channel; a colour slice is converted to luma and counted in
`planes_converted_to_luma`. Greyscale TIFFs keep their sample type (Endrov
writes derived channels as float32, int32 or uint32), 8-bit slices give
`uint8`, 16-bit PNG/TIFF `uint16`. The format is detected per file, so a
channel may mix them. No pixel is resampled or rescaled.

JPEG decoders may legitimately differ by one grey level, because the standard
does not fix the inverse DCT's rounding. Against libjpeg-turbo (as used by PIL,
ImageJ and Endrov's Java ImageIO), `zune-jpeg` gives identical values for about
99.75% of S-BIAD191 pixels and never differs by more than 1.

Rendering windows come from an exact histogram of every level-zero sample
(not a subsample), with the same Fiji auto-contrast rule as other inputs; for
32-bit and float channels, the window is the finite data range.
GFP/YFP channels are shown green, RFP/mCherry red, others grey.

## Chunks, Memory and Speed

The chunk shape is `(1, 1, --chunk-depth, --tile-height, --tile-width)`,
by default `(1, 1, 32, 64, 64)`: one time point per chunk, so analysis can
read or process frame by frame, and at most 128 Ki voxels, well under
newvolim's 1 Mi-voxel GPU page. The pyramid uses the same planner as other
inputs: XY is halved until the voxels are about isotropic, then XYZ, until the
coarsest level fits the viewer's whole-volume overview.

Work is one (channel, frame) stack per task: a worker reads and decodes every
slice of the frame, writes its level-zero chunks, and derives each coarser
level from the stack in memory. Frames are independent and no chunk is shared,
so `--workers` tasks run at once and memory stays near `--workers` stacks
(a 672x510x70 DIC stack is 24 MB) whatever the recording size. Each slice is
read once.

On local disks conversion is decode-bound: `ceh37_030306.ost.zip` (4.9 GB, 7
channels, 34k PNG/TIFF slices) takes 17 s on 40 cores at 0.5 GB peak memory.
On network file systems the cost is creating chunk files, which grows with
their number. Writing the same recording to NFS took 7m53s with the default
64x64 tiles (123k files) and 2m05s with `--tile-width 128 --tile-height 128`
(33k files, 512 Ki voxels per chunk, still within one newvolim page). So use
larger tiles for network storage.
