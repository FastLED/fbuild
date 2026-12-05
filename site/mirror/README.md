# site/mirror

fbuild's server-side download fallback settings (FastLED/fbuild#1810, #1815),
in [zackees/manifest.json](https://github.com/zackees/manifest.json) v1 format:

- `manifest.json`: an `Index` mapping each registry owner (the first segment of
  a `dl.registry.platformio.org/download/` path) to a shard via
  `{url, sha256, size_bytes}`.
- `shards/`: one `Release` per owner. Each component lists
  `urls: [bucket, registry]`, `size_bytes`, and a `sha256` that fbuild computed
  from the bucket's own copy. fbuild rejects bucket bytes that don't match it.

Clients fetch from <https://fastled.github.io/fbuild/mirror/manifest.json>,
then from the raw copy on `main`. See `crates/fbuild-packages-fetch/README.md`
for client behaviour.

Do not hand-edit these files. Regenerate them after the bucket changes.
The generator writes the owner shards, the `@names-*` shards and the Index.
`@esp-libs` (`ci/publish_esp_slices.py`) and `@esp-toolchain`
(`ci/publish_toolchain_slices.py`) belong to other tools: a regeneration keeps
their shards and Index entries exactly as committed (FastLED/fbuild#2040).

Only new, resized or replaced objects are downloaded and hashed: the generator keeps
`site/.mirror-hashes.tsv` (git-ignored, one `size\tetag\tsha256\tkey` line per
object) so an object replaced with same-size bytes is noticed by its changed
ETag, and a bare re-run keeps the version the shards already carry
(FastLED/fbuild#1825).

```bash
uv run --no-project --with boto3 python ci/gen_mirror_manifest.py --backend r2 --credentials ~/.config/cloudflare/agent.env
uv run --no-project --with boto3 python ci/sync_artifact_backend.py verify \
    --src-backend do-spaces --src-credentials ~/.config/do-spaces/credentials.json \
    --dst-backend r2 --dst-credentials ~/.config/cloudflare/agent.env \
    --manifest site/mirror/manifest.json
```

### Schema compatibility note

`site/mirror/manifest.json` carries two fbuild Decision 3 / Decision 5 top-level
extensions — `serial` (monotonic anti-rollback counter) and `mirrors[]`
(ordered storage backends: Cloudflare R2 primary, DigitalOcean Spaces fallback)
— and `@esp-libs` / `@esp-toolchain` shards carry `Asset.slices` / `Asset.key`.
Because the upstream `zackees/manifest.json` v1 JSON Schema sets
`additionalProperties: false` on `Index` and `Asset`, strict `manifest-validate`
validates owner shards (`site/mirror/shards/[0-9a-f]*.json`) while rejecting
`manifest.json` until those fields are upstreamed into `manifest.schema.json`:

```bash
uvx --from git+https://github.com/zackees/manifest.json manifest-validate site/mirror/shards/[0-9a-f]*.json
```

### R2 public-bucket note (`_state/manifest.db*`)

Cloudflare R2's managed public domain (`pub-*.r2.dev`) exposes every object in
bucket `fbuild` (unlike DigitalOcean Spaces' per-object private ACLs). The
internal mirror state database `_state/manifest.db` (and its `.bak-*` snapshots)
contains only public PlatformIO registry inventory (`packages`, `files`, `meta`
— zero credentials or secrets) and is uploaded with `Cache-Control: no-store`.
