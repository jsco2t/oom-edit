# Local dependency patches

This directory contains complete crate sources used through the workspace's
`[patch.crates-io]` entries. These are maintained source inputs, not generated
copies under `vendor/`. Cargo therefore excludes the replaced registry packages
when `make vendor` regenerates `vendor/`; the absence of `vendor/hjkl-buffer`,
`vendor/hjkl-engine`, `vendor/tree-sitter-md`, and `vendor/boxmaid` is intentional.

## Provenance and removal criteria

| Crate | Base release | crates.io package checksum | Upstream commit | Reviewed local delta | Remove the patch when |
| --- | --- | --- | --- | --- | --- |
| `boxmaid` | `0.1.1` | `646fa9671ff6b6139974dd24d79b17129e7217be5929ef4500d516f369a9f676` | `381dcee658264196eb6c9b21116ee67aab318aa8` | Bounded, fallible canvas allocation and graph/numeric work; library-only packaging with existing `regex`; [full fork notes](boxmaid/PATCHES.md). | A compatible upstream release provides equivalent work/allocation bounds and the renderer plus editor integration suites pass without the fork. |
| `hjkl-buffer` | `0.39.0` | `8c9f9314b826a7e6c2bb4531442b0e73d279e785f9e74685f806ac4762c7f237` | `fa25c86eb122573784ebc29ff64e911933072f68` | One public, read-only `Buffer::current_undo_seq` accessor returning the current undo node's stable sequence number under the existing mutex. | A compatible `hjkl` family release exposes an equivalent public O(1) history-state identity and the dirty-tracking conformance suite passes without the fork. Version `0.41.2`, checked 2026-08-07, does not yet do so. |
| `hjkl-engine` | `0.39.0` | `fae8e2de24aacf87fe7449d2ecc58727e98552f205245eb291622285eece3cc8` | `fa25c86eb122573784ebc29ff64e911933072f68` | Strip Ropey line breaks by character boundary in `rope_row_range_str` and `rope_line_to_str`; the upstream one-byte assumption panics on NEL and other multibyte line separators during Insert exit. | A compatible release handles Unicode line separators in both helpers and the NEL Insert-exit regression passes without the fork. |
| `tree-sitter-md` | `0.5.3` | `2efd398be546456c814598ee56c0f51769a77241511b4a58077815d120afa882` | `f969cd3ae3f9fbd4e43205431d0ae286014c05b5` | ASCII digit checks; Cargo-profile-controlled optimization guards; one batched prose token for eligible top-level lines, with regenerated block tables and unchanged full inline parsing. Restore upstream shared grammar inputs for offline regeneration. | A compatible release provides equivalent Unicode safety and first-frame performance while the exact named-tree/highlighting, source provenance, conformance and unchanged release gates pass without the fork. |

The package checksums above authenticate the original immutable crates.io
archives. `.cargo-checksum.json` files are deliberately not retained inside the
patch directories: their per-file hashes become false as soon as a local source
file changes, and Cargo does not use them for path-patched packages. The
`.cargo_vcs_info.json` files are retained because they accurately identify the
upstream source commits and paths.

## Supply-chain assessment

The three pre-existing hjkl/tree-sitter crates were already accepted, exact-pinned
runtime dependencies before their patches were introduced. Those patches add no
package or transitive dependency, so their adoption/popularity baseline is unchanged.
All three remain MIT
licensed. Maintenance is checked against upstream releases and source before
each update. Hand-written deltas are reviewed directly; generated Markdown tables
are validated against pinned regeneration and semantic characterization tests.

Boxmaid is a new MIT dependency. Its upstream archive is preserved as a bounded
library fork and uses only the already-vendored `regex` family, adding no new
transitive packages. The source, adoption, license and hand-roll assessment is in
[`docs/dependencies.md`](../docs/dependencies.md#bounded-mermaid-renderer). Its
22 diagram parsers/layouts fill a larger gap than a small project-owned helper;
the local safety limits prevent tiny numeric or graph inputs from expanding into
unbounded work. `make test-mermaid-renderer` and the normal gates verify the fork.

The `hjkl-buffer` behavior cannot be safely hand-rolled in oom-edit without
mirroring the engine's branching, pruning, and history-node identity. The
`hjkl-engine` correction belongs in the engine-owned Insert session; duplicating
that state in oom-edit would be less reliable. The
`tree-sitter-md` corrections retain the existing parser: ASCII comparisons,
a profile-controlled build define guarding both generated pragma blocks, and
a narrow block-token batching path. The latter reuses the existing table scan
only for unindented ASCII-word-starting top-level prose at document start or
after a completed blank line, with no unescaped table pipes. Inline parsing is
unchanged and complete; full named-node source ranges remain available before
construction returns. Zero-optimization debug profiles retain upstream's
compiler directives.

## Reproducing Markdown tables

`common/common.js` is restored unchanged from the upstream commit above;
`tree-sitter.json` restores its grammar metadata. Before introducing batching,
these inputs reproduced the original block `parser.c` byte for byte with
Tree-sitter 0.26.3. The normalized and original package manifests now include
both inputs. No additional Cargo package is required.

With a locally installed, exactly versioned Tree-sitter 0.26.3 CLI:

```console
make grammar-generate TREE_SITTER=/path/to/tree-sitter
make grammar-generation-test
make test-first-frame
```

The generator uses ABI 15, removes extension-toggle environment overrides,
preserves the existing pinned C headers and reapplies the optimization guard.
Normal builds compile the checked-in C and never invoke the generator, fetch
sources, or load grammars dynamically. `GRAMMAR_OUTPUT=/path/to/scratch` can
regenerate into a separate directory for a byte comparison.

## Updating or removing a patch

1. Check the newest compatible upstream release for an equivalent fix or API.
2. Review its license, maintenance signal, dependency changes, and complete
   source diff before changing the exact pin.
3. If the patch remains necessary, replace the directory with the exact release
   sources, reapply only the documented delta, and update the provenance table.
   If upstream contains the fix, remove the `[patch.crates-io]` entry and the
   corresponding patch directory instead.
4. Run `make vendor` so `vendor/`, `Cargo.lock`, and Cargo's source replacement
   agree.
5. Run `make check`, including the dirty-tracking conformance cases and the
   deterministic Unicode Markdown regression test.
6. Update this record and `docs/dependencies.md` in the same change.
