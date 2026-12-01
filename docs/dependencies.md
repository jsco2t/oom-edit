# Dependencies

This document records direct `oom-edit-core` dependencies, reviewed workspace dependency
changes, and transitive exceptions, including license, rationale, and hand-roll assessment.

The 0.4.0 rendered Normal/Select migration added no dependency and did not
change the resolved third-party graph or `vendor/`. The 0.5.0 spell-checking
release adds only the first-party `oom-spell` package and the pinned static data
described below; the resolved third-party graph and `vendor/` remain unchanged.

## Bounded Mermaid renderer

`oom-edit-core` adds the exact registry pin `boxmaid =0.1.1`, with default
features disabled. A workspace `[patch.crates-io]` override selects the audited
source under `patches/boxmaid`, matching the existing hjkl/tree-sitter forks.
The fork is excluded from
workspace membership. Its library depends only on the existing locked `regex`
family; the renderer itself adds no transitive package. `make vendor` records
the local package and core edge. The required advisory upgrades below also change
two existing registry packages in the vendored tree.

- **License:** MIT. The unmodified upstream grant remains in the fork and is
  reproduced in `THIRD-PARTY-NOTICES.md` and the binary's bundled notices.
- **Maintenance signal:** upstream repository `rickthegreatest/boxmaid` was created
  and last pushed on 2026-10-18 when checked on 2026-12-01. This is a young project,
  not an established maintenance history. The local fork adds checked allocation
  and work budgets, with exact notebook, representative-family and rejection tests.
- **Popularity baseline:** GitHub reported one star and zero forks on 2026-12-01.
  Adoption is limited; the small library graph and auditable local source are the
  reasons for selection, rather than popularity.
- **Source review:** the crates.io archive SHA-256, upstream commit, original
  manifest, safety changes and limits are recorded in
  [`patches/boxmaid/PATCHES.md`](../patches/boxmaid/PATCHES.md). The library forbids
  unsafe code and has no build script, terminal or network dependencies. The
  original CLI/widget/example sources are inactive. Review covered parser/layout
  allocation and numeric paths, including packet ranges, Gantt dates/durations,
  grouped edges, graph ranks/segments and canvas dimensions. The editor maps owned
  cells to its existing semantic styles and exposes no Boxmaid type.
- **Could we hand-roll this?** Wiki-link syntax and local resolution use the
  existing parser plus project code, with no added dependency. Mermaid is a larger
  gap: maintaining parsers and layouts across 22 families would require thousands
  of lines. Reusing this narrow text library adds one external package and no new
  transitive packages, rather than a browser, JavaScript engine or image stack.
  Its selective syntax coverage and source fallback are documented in the Markdown
  spec and user guide.
- **Downstream identity:** consumers repeat the Boxmaid crates.io override at the
  editor's exact Git revision, alongside the existing patches. The independent
  consumer verifies all six guarded Git sources. `make vendor` preserves this
  fork under `patches/` and vendors the registry dependencies under `vendor/`,
  just as it does for the other patched crates.
- **Validation:** `make test-mermaid-renderer` owns the fork tests. Normal format,
  lint and test gates include the fork; `make deny` and `make audit` evaluate the
  resulting full dependency graph.

## Required parser and Rustix advisory updates

The first full gate rejected the previous parser and a pre-existing transitive
soundness advisory. This change upgrades `pulldown-cmark` from 0.13.4 to the exact
0.13.6 pin, and the locked transitive `rustix` from 1.1.4 to 1.1.6. There are no
new transitive packages or advisory exceptions.

- **Reason:** enabling wiki-links reaches
  [RUSTSEC-2026-0414](https://rustsec.org/advisories/RUSTSEC-2026-0414.html) and
  [RUSTSEC-2026-0433](https://rustsec.org/advisories/RUSTSEC-2026-0433.html).
  Version 0.13.6 contains both fixes. The zero-advisory gate also requires fixing
  [RUSTSEC-2026-0486](https://rustsec.org/advisories/RUSTSEC-2026-0486.html), whose
  zero-length extended-attribute buffer fix is in Rustix 1.1.6. The editor does
  not call those attribute APIs; the project policy includes transitive unsoundness.
- **Licenses:** pulldown-cmark remains MIT. Rustix remains
  `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT`; the MIT alternative complies
  with project policy. Applicable license files are unchanged.
- **Maintenance and adoption:** official GitHub metadata on 2026-12-01 reported
  2,773 stars / 329 forks for `pulldown-cmark/pulldown-cmark` and 2,178 stars /
  338 forks for `bytecodealliance/rustix`; both repositories were active and last
  pushed on 2026-11-30. These are patched releases from existing upstreams, with
  fixes linked by RustSec. Both packages were in the workspace before this work.
- **Vendored review:** only these two registry package directories change. Both
  archives match their lockfile checksums and all 381 file hashes in their vendored
  checksum manifests verify. Review covered the wiki-link parser fixes, Rustix
  zero-buffer handling, manifests and build scripts; test-generation and compiler
  probing changes add no build-script networking or new external executable.
  Runtime tests cover the workspace integrations. An empty-alias regression first
  produced 63 links instead of six on 0.13.4, then passed on 0.13.6.
- **Could we hand-roll this?** Replacing a complete CommonMark parser or the
  established platform I/O dependency graph is disproportionate and would not be
  a smaller or safer fix. Updating the existing packages clears the advisories
  while retaining the current ownership boundaries and permissive licenses.

## Direct SHA-256 dependency for disk versions

The editor core promotes already-locked and already-vendored `sha2 =0.10.9` to a
direct dependency for content-validated disk versions. This changes only the
`oom-edit-core` dependency edge in `Cargo.lock`; it adds no resolved package,
build script, or changed file under `vendor/`.

- **License:** `MIT OR Apache-2.0` in the pinned vendored manifest and upstream
  [crate manifest](https://github.com/RustCrypto/hashes/blob/master/sha2/Cargo.toml),
  both allowed by repository policy.
- **Maintenance:** the upstream [changelog](https://github.com/RustCrypto/hashes/blob/master/sha2/CHANGELOG.md)
  records 0.10.9 and the later 0.11.0 release; the RustCrypto hashes repository
  remains active. The exact 0.10.9 pin is retained because it is already in the
  locked, audited graph.
- **Popularity baseline:** the upstream [RustCrypto hashes repository](https://github.com/RustCrypto/hashes)
  has roughly 2.2k stars as checked on 2026-09-25, and the crate is already a
  transitive dependency of this workspace.
- **Vendored diff:** none. Review of the lockfile shows one added direct edge;
  the 0.10.9 vendored source, checksum and transitive packages are unchanged.
- **Could we hand-roll this?** A small noncryptographic hash would be easy but
  would weaken the version identity used to authorize overwrites and reloads.
  Writing our own SHA-256 would add security-sensitive code and test burden for
  no supply-chain reduction because `sha2` is already resolved and vendored.

## First-party `oom-spell` crate

FR-9 adds `oom-spell =0.1.0` as an exact local path dependency of
both `oom-edit-core` and `oom-edit`. This creates the planned dependency diamond
without adding any external package, transitive code, build script, or vendored
source. The crate inherits the workspace MIT license and is guarded by a
standalone `cargo tree` test that requires its normal dependency graph to
contain only `oom-spell` itself.

- **Maintenance and review:** the implementation is maintained in this
  repository and reviewed with the workspace. Its curated facade owns only
  normalization, resumable dictionary construction, lookup, and bounded OSA
  suggestions; it has no filesystem, Markdown, editor, terminal, clock, or
  network knowledge.
- **Popularity baseline:** not applicable to first-party code.
- **Vendored diff review:** not applicable; `Cargo.lock` gains only the local
  package and the two direct path edges, while `vendor/` is unchanged.
- **Could we hand-roll this?** Yes, and this crate is that deliberately narrow
  greenfield implementation. Importing a spell, tokenizer, or distance crate
  is forbidden by FR-9.8 and would add a much larger dependency and licensing
  surface.

## Bundled SCOWL word-list data

The committed `en_US`, `en_CA`, and `en_AU` size-60 plain word lists are generated from
the official ESDB/SCOWL speller release `2026.02.25`. They are data inputs, not Rust
dependencies, and add no package or transitive code to the resolved Cargo graph.

- **License and scoped approval:** `HPND-sell-variant`, approved on 2026-08-13 only for
  these three hash-pinned SCOWL-generated assets. The approval does not extend to
  arbitrary future SCOWL releases, Hunspell affix files, or alternate dictionaries.
- **Provenance:** official SourceForge archives
  `wordlist-en_{US,CA,AU}-2026.02.25.zip`; archive, output, release, source-member,
  license-source, header-version, and entry-count details are recorded in
  `crates/oom-edit/assets/dict/PROVENANCE.txt` and enforced by
  `make data-license-check`.
- **Normalization:** extract only the locale-named `.txt` member; validate UTF-8 and
  strict sorted uniqueness; convert CRLF to LF; retain every entry; guarantee exactly
  one final newline; prepend the applicable copyright, SPDX, and license pointer header.
- **Obligations:** every asset retains Kevin Atkinson's copyright notice; en_AU also
  retains Benjamin Titze's notice. Complete unmodified permission notices and warranty
  disclaimers ship in `SCOWL-LICENSE.txt`, `THIRD-PARTY-NOTICES.md`, and binary
  `--licenses` output. The plain lists are not relabeled MIT/BSD, and Geoff Kuenning's
  affix-file BSD terms are not attributed to them.
- **Maintenance signal and review:** release `2026.02.25` was generated by the active
  official word-list distribution on 2026-02-25. Intake reviewed the complete archive
  member lists and controlling locale README notices; only the three `.txt` members are
  redistributed. A crate popularity baseline is not applicable to static dictionary data.
- **Could we hand-roll this?** No. Curating and maintaining three 100,000-plus-entry
  English dictionaries in-project would be less auditable and substantially more
  error-prone than admitting the narrow, reproducible upstream data under its permissive
  grant. The spell engine itself remains greenfield and dependency-free.
- **Update/removal condition:** any release, archive hash, authorship, notice, header,
  normalization, or output change requires a fresh license/content review and explicit
  approval before updating the pinned manifests. Remove all three assets and their
  attribution surfaces together if the grant can no longer be satisfied.

## Runtime dependencies

| Crate | Exact version | License | Why it's needed | Could we hand-roll this? |
| --- | --- | --- | --- | --- |
| `boxmaid` | `=0.1.1` | MIT | Bounded terminal-text Mermaid rendering in Normal/Select; see the assessment above. | No. Maintaining 22 diagram parsers and layouts would require thousands of lines. |
| `hjkl-engine` | `=0.39.0` | MIT | Core editing engine: document model, undo/redo, search, commands. Provides the `Engine` type that `oom-edit-core` wraps. | No. Deeply complex state machine with undo/redo, search, and command dispatch. Hand-rolling would be thousands of lines. |
| `hjkl-buffer` | `=0.39.0` | MIT | Rope-based text buffer with cursor/selection model. Required by `hjkl-engine`. | No. Rope data structure with offset tracking is non-trivial. |
| `hjkl-vim` | `=0.39.0` | MIT | Private editing mechanics behind the four-mode public session. Its Normal/Insert/Visual states are confined to `vim.rs`; rendered Select translates renderer-neutral character, line, and block projections through that wrapper. | No. Complete Vim keymap, command parsing, and undo/redo transitions. |
| `tree-sitter` | `=0.26.11` | MIT | Incremental parser runtime. Required by all grammar crates. | No. C FFI bindings to the tree-sitter library. |
| `tree-sitter-md` | `=0.5.3` | MIT | Markdown grammar for syntax highlighting of fenced blocks and front matter. | No. Hundreds of rules for markdown syntax. |
| `tree-sitter-rust` | `=0.24.2` | MIT | Rust grammar (for highlighting Rust code blocks). | No. |
| `tree-sitter-python` | `=0.25.0` | MIT | Python grammar (for highlighting Python code blocks). | No. |
| `tree-sitter-javascript` | `=0.25.0` | MIT | JavaScript grammar (for highlighting JS code blocks). | No. |
| `tree-sitter-typescript` | `=0.23.2` | MIT | TypeScript grammar (for TS/TSX code blocks). | No. |
| `tree-sitter-go` | `=0.25.0` | MIT | Go grammar (for Go code blocks). | No. |
| `tree-sitter-bash` | `=0.25.1` | MIT | Bash/shell grammar (for shell code blocks). | No. |
| `tree-sitter-json` | `=0.24.8` | MIT | JSON grammar (for JSON code blocks). | No. |
| `tree-sitter-c` | `=0.24.2` | MIT | C/C++ grammar (for C code blocks). | No. |
| `tree-sitter-yaml` | `=0.7.2` | MIT | YAML grammar (for YAML front matter). | No. |
| `tree-sitter-toml-ng` | `=0.7.0` | MIT | TOML grammar (for TOML front matter). Replaced `tree-sitter-toml` due to tree-sitter ABI incompatibility (see below). | No. |
| `pulldown-cmark` | `=0.13.6` | MIT | Markdown parser for rendering and offset-based event iteration. Used to parse markdown and map front-matter boundaries. | No. Full CommonMark parser with extensions. |
| `gray_matter` | `=0.3.2` | MIT | Front-matter extraction (YAML + TOML). Parses `---` delimited metadata blocks at document start. | Small: front-matter extraction is ~50 lines of regex. Could be hand-rolled, but gray_matter is well-tested and handles edge cases (quoted values, escape sequences). |

## Patched dependencies

| Crate | Version | License | Why patched | Patch |
| --- | --- | --- | --- | --- |
| `boxmaid` | `0.1.1` (local fork) | MIT | Check canvas allocation, graph expansion and numeric work before rendering; exclude inactive terminal/CLI dependencies. | [`patches/boxmaid/PATCHES.md`](../patches/boxmaid/PATCHES.md) + `[patch.crates-io]` in root `Cargo.toml` |
| `dirs-sys` | `0.5.0` (local fork) | MIT OR Apache-2.0 | Removed transitive dependency on `option-ext` (MPL-2.0, copyleft). Hand-rolled the 3-line `OptionExt::contains` utility locally. | `crates/dirs-sys-patched/` + `[patch.crates-io]` in root `Cargo.toml` |
| `hjkl-buffer` | `0.39.0` (local fork) | MIT | Exposes the current undo node's stable sequence through one read-only accessor. Dirty tracking cannot derive this identity from undo depth, while serializing the full undo tree on each history key violates the editor latency budget. | `patches/hjkl-buffer/` + `[patch.crates-io]` in root `Cargo.toml` |
| `hjkl-engine` | `0.39.0` (local fork) | MIT | Uses Ropey character boundaries to strip CRLF and Unicode line separators from row snapshots. Upstream subtracts one byte, which can split NEL and panic on Insert exit. | `patches/hjkl-engine/` + `[patch.crates-io]` in root `Cargo.toml` |
| `tree-sitter-md` | `0.5.3` (local fork) | MIT | Replaces two unsafe `isdigit` calls with ASCII checks; honors optimized Cargo profiles; batches eligible top-level prose into one block token while retaining full inline parsing, named nodes and source ranges. | `patches/tree-sitter-md/` + `[patch.crates-io]` in root `Cargo.toml` |

The `hjkl-buffer` patch does not change the dependency graph or existing engine
behavior, but it does add one public read-only API. oom-edit calls that API when
it records or re-evaluates a save point, paying one mutex-protected O(1) read of
the current undo node's sequence number. The pinned upstream release is actively
integrated through the existing `hjkl` family and conformance suite, and the
local diff was reviewed as that single accessor. Hand-rolling an undo-state
mirror in oom-edit was rejected because it would duplicate branching and
pruning semantics and could silently diverge from the engine. Version 0.41.2,
the latest release checked on 2026-08-07, still does not expose an equivalent
public O(1) accessor. The license and transitive dependency tree are unchanged.

The Unicode-safety part of the `tree-sitter-md` scanner patch changes the ordered-list
scanner's two digit checks. An explicit `'0'..='9'` comparison preserves CommonMark's ASCII marker
semantics without truncating Unicode input to `unsigned char`. Restricting
editor input or the property-test generator was rejected because the scanner
bug is reachable with valid Markdown in production. The pinned release and
current upstream source both contain the unsafe calls, so no released upgrade
is available. The license and transitive dependency tree are unchanged.

The generated block and inline parsers also contain pragmas that force
optimization off on GCC, Clang and MSVC even in release builds. The local build
script defines `TREE_SITTER_MD_OPTIMIZED_BUILD` only when Cargo's `OPT_LEVEL` is
nonzero; a guard around those pragmas then leaves optimization to the existing
compiler profile. Debug level zero retains upstream's setting.

The block grammar additionally accepts one external token for an unindented,
ASCII-letter-starting top-level line at document start or after a completed blank
line, provided the existing table-header scan finds no unescaped table pipe.
That scan already consumes the complete line; returning one token avoids repeated
word/whitespace/punctuation reductions. Containers, continuation lines, table
headers, reference definitions, fences and other block starts retain their
original paths. The complete block tree is still built synchronously, and the
unchanged inline grammar still parses actual Markdown syntax over each full
inline source range. No highlighting is deferred to make the first frame faster.

This narrow scanner/grammar change is hand-written; replacing Markdown parsing
or importing another parser would expand the dependency and compatibility surface.
The original MIT license, versions and transitive graph are unchanged. Restored
`common/common.js` and `tree-sitter.json` inputs come from the recorded upstream
commit. `make grammar-generate` reproduces the block tables offline with exactly
Tree-sitter 0.26.3 and ABI 15, preserves pinned headers and reapplies the build guard.
Named-tree byte/point ranges and complete highlights are characterized against
the pre-batching parser, with structural-edit equivalence, provenance, Markdown
conformance, build-profile guards and unchanged release benchmarks protecting
the patch. See [patch provenance](../patches/README.md) for regeneration details.

The `hjkl-engine` patch changes only the two rope row-string helpers and adds
focused tests. Ropey treats NEL and Unicode separators as line breaks, so
subtracting one byte from the next line start can split a UTF-8 character.
Character-index conversion preserves the exact boundary. The fixed helper is
used by the existing Insert-exit session finalizer; there is no reliable
application-level replacement for that engine-owned lifecycle. The pinned
license and transitive dependency tree are unchanged.

All three forks replace crates.io packages through `[patch.crates-io]`; they are
maintained source inputs, not generated `vendor/` entries. Consequently,
`make vendor` intentionally omits `vendor/hjkl-buffer`,
`vendor/hjkl-engine`, and `vendor/tree-sitter-md`. Their exact upstream provenance, reviewed deltas,
removal criteria, and update procedure are recorded in the
[patch maintenance record](../patches/README.md). These patches do not add new
third-party packages, so their popularity baseline is the one already accepted
for the pinned dependencies; the patch review instead covers upstream activity,
license continuity, the complete local diff, and whether the change can be
implemented safely within oom-edit.

## Tree-sitter ABI note

`tree-sitter-toml` (v0.20.0) depended on `tree-sitter = "0.20"`, which is ABI-incompatible with the `tree-sitter = "0.26"` used by all other grammar crates. This caused a dual-version conflict where `tree_sitter::Language` types from different versions were incompatible. The fix was to replace `tree-sitter-toml` with `tree-sitter-toml-ng` (v0.7.0), which uses `tree-sitter-language` (version-independent) like the other grammar crates.

## Crossterm 0.29 dependency review

The TUI's direct Crossterm pin was aligned from `=0.28.1` to `=0.29.0`, the version already
selected by Ratatui 0.30.2's Crossterm backend. This adds no package to the resolved graph.

- **License:** MIT in both releases; the vendored license text is unchanged and remains on
  the cargo-deny allowlist.
- **Maintenance signal:** as checked on 2026-08-09, the upstream
  [crossterm-rs/crossterm](https://github.com/crossterm-rs/crossterm) repository is not
  archived and was last pushed on 2026-08-08.
- **Popularity baseline:** as checked on 2026-08-09, the upstream repository has 4,176 stars
  and 402 forks. Crossterm 0.29 is also Ratatui 0.30.2's selected backend, so this change
  consolidates on the version already exercised by the workspace's renderer.
- **Vendored diff review:** 0.29 retains the Rust 1.63 minimum, MIT license, event, Windows,
  and bracketed-paste features used by oom-edit. Its relevant changes add event helpers and
  move the Unix backend from Rustix 0.38 to Rustix 1; the only listed breaking change affects
  `KeyModifiers` display formatting, while oom-edit matches typed key modifiers rather than
  parsing that display text. Both Crossterm releases were already vendored before this
  consolidation, so `make vendor` changes no retained third-party source: it only deletes
  packages that became unreachable and normalizes unambiguous lockfile references.
- **Hand-roll assessment:** rejected. Reimplementing cross-platform raw mode, alternate-screen
  control, key/mouse/resize decoding, bracketed paste, and terminal restoration would replace
  a mature library with a large OS- and terminal-specific safety surface. It would also
  duplicate the backend Ratatui already selects.

The three primary obsolete vendored lineages removed are `crossterm 0.28.1`, `rustix
0.38.44`, and `linux-raw-sys 0.4.15`. Removing Rustix 0.38 also makes its off-target Windows
support branch unreachable: `windows-sys 0.59.0`, `windows-targets 0.52.6`, and the eight
0.52.6 architecture packages. No retained vendored file changes, and no new package or local
fork is introduced.

## Transitive dependency risks

- **`hjkl` ecosystem**: `hjkl-engine` → `hjkl-bonsai` → `hjkl-xdg` → `dirs` → `dirs-sys` (patched). The `hjkl` crates are pinned pre-1.0 and fast-moving.

### LRU 0.18.2 soundness remediation

The transitive `lru` dependency was updated from 0.18.1 to 0.18.2 after
`RUSTSEC-2026-0253` identified a panic-safety use-after-free in `LruCache::pop`. Ratatui-core
owns the dependency and accepts the patched release through its existing `lru = "0.18"`
requirement, so no direct dependency or application API changed.

- **License:** MIT; unchanged from 0.18.1 and already permitted by `deny.toml`.
- **Maintenance signal:** the patched 0.18.2 release directly addresses the upstream soundness
  advisory affecting the locked version.
- **Popularity baseline:** unchanged. This remains the established cache implementation selected
  by Ratatui-core rather than a newly introduced package or direct dependency.
- **Vendored diff review:** limited to the upstream panic-safety correction and crate metadata for
  the 0.18.2 patch release; the obsolete 0.18.1 vendored source is removed.
- **Hand-roll assessment:** rejected. Ratatui-core owns the cache usage, and replacing its
  transitive implementation locally would create an unnecessary maintained fork.

`make audit` and the audit step inside `make check` use `-D warnings`, ensuring future
informational soundness advisories fail the gate instead of appearing beneath a successful exit.

### Duplicate lineages eliminated

- Direct `crossterm 0.28.1` was aligned with Ratatui's `crossterm 0.29.0` backend.
- The old Crossterm branch's `rustix 0.38.44` and `linux-raw-sys 0.4.15` dependencies were
  removed with it. Their exclusive Windows support packages were pruned as described above.

### Temporarily accepted duplicate lineages

`deny.toml` contains exact exceptions for the older side of each incompatible upstream
requirement. `make deny` uses `-D warnings`, so an exception that becomes stale fails the gate
and must be removed rather than silently accumulating.

| Exact exception | Upstream owner and reason Cargo cannot unify it | Removal condition |
| --- | --- | --- |
| `foldhash 0.1.5` | `gray_matter -> yaml-rust2 -> hashlink -> hashbrown 0.15` requires foldhash 0.1, while current hashbrown lines use foldhash 0.2. | Remove when the `gray_matter` YAML stack adopts hashbrown 0.16 or newer. |
| `hashbrown 0.15.5` | `gray_matter -> yaml-rust2 -> hashlink` requires the incompatible 0.15 line. | Remove when `hashlink` upgrades that requirement. |
| `hashbrown 0.16.1` | `ratatui -> ratatui-core -> kasuari` requires 0.16, while the rest of the current graph can use 0.17. | Remove when `kasuari` adopts hashbrown 0.17 or newer. |
| `syn 2.0.119` | Ratatui's `instability`/Darling macros, Crossterm's `derive_more`, and the current thiserror/tracing derive stacks require syn 2, while `serde_derive` requires syn 3. | Remove when those proc-macro owners converge on syn 3. |
| `toml 0.9.12+spec-1.1.0` | `gray_matter` requires TOML 0.9, while oom-edit and hjkl require TOML 1.1. | Remove when `gray_matter` adopts TOML 1.x. |
| `toml_datetime 0.7.5+spec-1.1.0` | `gray_matter -> toml 0.9` requires `toml_datetime` 0.7, incompatible with TOML 1.1's line. | Remove when `gray_matter` adopts TOML 1.x. |
| `winnow 0.7.15` | `gray_matter -> toml 0.9` requires winnow 0.7, while TOML 1.1 requires winnow 1.0. | Remove when `gray_matter` adopts TOML 1.x. |
