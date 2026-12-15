# Changelog

## 0.9.0 (unreleased)

- Read and write V1.13 only. Typed 64-bit recipe keys identify assets and their
  dependencies. `mesh(name)` resolves an alias and `read_mesh(key)`
  loads the mesh. Per-kind key iterators include anonymous assets.
- Bake unique recipes in parallel and write them in a deterministic order.
  Mesh metadata hooks receive the keys of the meshes in each batch.

## 0.8.2 (unreleased)

- Set `animation-compression = 'acl'` to compress skeletal animations. Ordinary
  reads decompress them automatically. `PakBuf::read_compressed_animation[_id]`
  lets you keep them compressed in memory and decode poses during playback.
- Read V1.11 and V1.12. Only packs containing compressed animations use V1.12.
  Building the reader or baker requires a C++17 compiler.

## 0.8.1 (unreleased)

- Remove redundant homepage metadata to silence a Cargo warning. The API and
  archive format are unchanged from 0.8.0.
- Enable `dunce`, `gltf`, `mikktspace`, `ordered-float`, and `toml` only with
  the `bake` feature. Runtime-only builds no longer compile those dependencies.

## 0.8.0 - 2026-11-21

### Upgrading from 0.7

- Pak now writes and reads archive format **V1.11**. Archives from `pak` 0.7.6
  use V1.0 and must be rebaked from their source assets. Upgrade the baker and
  runtime reader together.
- Debug baking stores reusable group payloads in `.pakseg` files. Keep the root
  `.pak` and all referenced segments together. Release bakes still produce a
  self-contained `.pak`.
- `MaterialInfo` is cloneable rather than `Copy` and now carries authored
  metadata. Rebuild consumers against the new API.

### Added

- Bake primitive-local, authored, and grouped mesh LODs, including optional
  joining and voxelization. Runtime consumers must select grouped LODs as
  complete snapshots. See [grouped surface LODs](docs/grouped-surface-lods.md).
- Read mesh LOD reports and include `pak::buf::MESH_LOD_PRODUCER` in consumer
  cache keys for generated LODs.
- Opt into high-quality BC texture mips. Add material occlusion support and
  hooks for baking derived assets such as opacity micromaps.
- Normalize asset keys across platforms. Mesh recipes can omit the second UV
  channel and control vertex-cache reordering independently.
