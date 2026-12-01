# Boxmaid 0.1.1 fork

The source is from the crates.io `boxmaid` 0.1.1 archive. Its SHA-256 is
`646fa9671ff6b6139974dd24d79b17129e7217be5929ef4500d516f369a9f676`.
The archive identifies upstream commit `381dcee658264196eb6c9b21116ee67aab318aa8`
and the `rust` directory in `.cargo_vcs_info.json`. The original MIT grant and
packaging manifest are in `LICENSE` and `Cargo.toml.orig`.

The local Cargo manifest builds the library with `regex` alone. It leaves the
upstream binary, example, and widget sources inactive and records the locked
library graph for isolated tests. The editor pins the exact registry version and selects this source through the
workspace crates.io patch, matching the other patched dependencies. Git consumers
repeat the same patch override at the editor revision; downstream verification
checks that the fork resolves from that exact revision.

The renderer accepts at most 8,192 source bytes, 256 lines, 1,024 rows or columns,
and 65,536 canvas cells. It rejects graphs beyond 128 nodes, 192 edges, 32
clusters, 16 cluster levels, 128 rank steps, 2,048 total segments, or 128
segments per rank. It checks these limits before expanding groups or routing
segments. The block renderer limits numeric spans and nesting. Packet fields
cannot exceed 4,096 bits. Gantt calculations reject oversize durations, check
epoch conversion, and advance whole weeks without a loop. The library returns a
typed error when it exceeds a limit.

Run the renderer tests from the repository root with `make test-mermaid-renderer`.
