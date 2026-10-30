# Plan: tile positions in OME-Zarr output

Agreed 2026-10-19. Motivation: stitching (blockflow `examples/tile-stitching`)
should place tiles from standard OME-Zarr metadata, not from instrument-specific
metadata or hand-given overlaps.

## Contract (format-independent)

A tile is one OME-Zarr image (a multiscale group). Its level-0
`coordinateTransformations` holds a `scale` and a `translation`, in physical
units, in the image's own axes. The translation places the tile's first voxel in
a physical frame that every tile of the sample shares, and the sample's other
images (e.g. autofluorescence) too, when that is known. Only `zarr.json`
changes; no chunk data.

Provenance goes in the group attributes, e.g.

```json
"img2omezarr": {"positions": {"source": "ome-plane|lavision|table|grid|none",
                              "detail": "...", "stage_axes": "x,-y,z"}}
```

Any producer can satisfy the contract: img2omezarr, bioformats2raw plus a
script, a vendor exporter.

## Constraints

- **bioformats-rs stays a faithful translation of Bio-Formats.** Format-specific
  position logic that Bio-Formats doesn't have lives in img2omezarr.
  `bioformats-rs/src/tiff/lavision.rs` is such a deviation today, and it
  moves here (step 3).
- Others deliver other formats, so a path that needs no code must exist: a
  table, or a grid.

## Sources, in order

1. **Standard OME metadata:** `Plane.PositionX/Y/Z` and `StageLabel`, as
   bioformats-rs returns them, with units.
2. **Format-specific extractors**, as modules under `src/convert/positions/`.
   Each one recognises its own files and knows its instrument's
   stage-to-image axis convention. The first is LaVision: `<Offset>`, plus
   `<TileConfiguration>` looked up by the file's own name, so a tile still
   gets its own position when its XML was copied from another tile.
3. **User-supplied:**
   - `--positions table.csv` (file or series → z, y, x, unit);
   - `--grid-pattern` plus `--overlap` or `--pitch`.
4. **None:** no translation is written, and the attributes record that.

**Axis mapping.** Each source has a default; `--stage-axes` (a permutation
with signs) overrides it.

**Sanity checks.** Duplicate positions, or positions inconsistent with the
tile sizes, warn, or refuse without `--force`. Real case: osf-cztq2 row 07
repeats row 00.

## `img2omezarr set-positions`

Applies sources 3 (and 1/2, when the original files are given) to existing
OME-Zarr images by rewriting only their `zarr.json`. Covers third-party
OME-Zarr, and fixing earlier conversions without converting again.

## Steps

1. The contract doc, plus `set-positions` with the table and grid sources.
2. In `convert`: the standard OME source, the axis mapping, the sanity checks
   and provenance.
3. Move the LaVision extractor from bioformats-rs to img2omezarr. bioformats-rs
   returns to Bio-Formats behaviour.
4. blockflow tile-stitching: neighbours from translated tile boxes; names and
   `--overlap` become fallbacks only.

Validate each step on the osf-cztq2 (40 tiles) and osf-sa3x8 (9 tiles)
conversions.

## Status (2026-10-19)

**Steps 1 and 2 are done**, uncommitted. The contract is in `docs/tile-positions.md`.

`set-positions` takes `--positions`, `--grid-pattern` / `--overlap|--pitch` with `--grid-unit`, `--grid-axes`, `--stage-axes`, `--force` and `--dry-run`. It writes atomically and refuses everything if anything fails.

`convert` / `batch` take positions from a table, a grid, or OME `Plane`/`StageLabel`, in that order. The sanity checks run over the whole batch.

Tests: 39 pass.

Real-data check on osf-cztq2:
- the mirror is in `/husky/henriksson/lightsheet-reference/positions/`;
- tile-stitching placed the tiles from translations, with no `--overlap`;
- with an identical pitch, the positions are identical to the earlier run.

Open:
- bioformats-rs doesn't expose `PositionXUnit`, so µm is assumed. Fixing that is parity work in bioformats-rs.
- Steps 3 and 4.

## Status (2026-10-19, later)

**Steps 3 and 4 are done**, uncommitted.

- Step 3: `src/convert/positions/lavision.rs` (the parsing moved from
  bioformats-rs, which no longer has it). It sits between the table/grid and
  the OME sources, looks each file up by its own name in any
  `TileConfiguration` of the batch, takes `<Offset>` only from a file's own
  XML, and maps with `x,-y,-z` by default, checked against the stitched
  osf-cztq2 and osf-sa3x8 (`docs/tile-positions.md`). `set-positions
  --from-originals DIR [--originals-match REGEX]` reads the originals' first
  TIFF directory. osf-cztq2's row 07 is refused.
- Step 4 (blockflow `tile-stitching`): with distinct translations, neighbours
  come from overlapping boxes; names and `--overlap` are fallbacks.

Open:
- The autofluorescence images carry no LaVision position (not part of a
  mosaic; `<Offset>` all zero), so nothing places a partial mosaic in them;
  blockflow's `atlas-registration` takes `--initial-translation` for that.
- osf-cztq2's row 07 would need its positions from another source (a table, or
  the grid).

