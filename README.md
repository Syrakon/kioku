# kioku

> From the Japanese 記憶 (*kioku*): memory — what is kept so that it can be
> recalled.

**kioku** is an embedded vector database engine written in pure Rust, built as
the memory of **griu**, a local AI. It stores embeddings together with the text
they were computed from and where that text came from, so that every answer can
be traced back to a source.

It is a fork of [inro](https://gitlab.com/syrakon/inro), the minimum-footprint
key-value engine, and keeps its single dominant criterion: the smallest
possible consumption of **disk, RAM and CPU**.

## Shape of use

Many small databases rather than one large one: one per project, plus one per
topic within it, each holding up to about a hundred thousand vectors. A query
searches only the databases that matter to it and returns nothing when nothing
is relevant enough, rather than the least bad matches.

## Design

- **Quantized search.** RaBitQ 1-bit codes over a structured random rotation
  for the scan, int8 vectors to re-rank the candidates. Any dimension.
- **Flat until it pays to index.** Small databases are scanned exhaustively;
  larger ones use IVF, trained explicitly, with each inverted list a
  contiguous key range in the B+tree.
- **The embedding model is pinned** in each database: a query or insert of the
  wrong dimension or from another model is an error, not silent garbage.
- **Provenance and a relevance threshold** are part of the API, not an
  afterthought.
- **Optional BM25 in the same file.** A database created with
  `CollectionOpts::lexical` also indexes the chunk text (English tokenizer,
  Porter stems, identifiers split into parts) in the same transactions as
  the vectors, for exact names, identifiers and numbers, where embeddings
  fail. `search_text` scores across several databases as if they were one,
  and `search_hybrid` fuses the vector and BM25 rankings with Reciprocal
  Rank Fusion.

The full design is in `docs/diseno-vectorial.md`.

## Status

**Vector layer: flat and IVF indexes implemented.** Quantization (phase 1),
the flat collection (phase 2) and IVF (phase 3) are in: insert, replace and
delete by source, explicit training, multi-database search with a relevance
threshold, provenance on every hit, and an invariant checker. Recall@10 is
1.0 flat against the stored int8 vectors and 0.999 with IVF at 100,000
vectors. Phase 4 measured cost on synthetic data (`cargo run --release
--example medidas`): about 1 KB per vector at D = 768, and 5 ms per query
with IVF at 100,000 vectors against 28 ms flat.

RAM per open database is about 94 KiB fixed, plus what searches leave
behind: the in-RAM index (up to ~130 B per vector at D = 768) and a page
cache of 1,024 pages (at most 4 MiB with 4 KB pages). A database of 2,000
vectors at D = 384 holds ~887 KiB once queried, 84 % of it cache. A
`Budget` caps the total across open databases, releasing idle page caches
first and in-RAM indexes only after; there is no cap by default.

Underneath is the engine inherited from inro — copy-on-write B+tree, free list, single-writer
transactions with lock-free readers, range delete by subtree unlink, per-page
authenticated encryption — renamed, with its temporal aggregation layer
removed. Zero runtime dependencies by default and zero `unsafe`, forbidden
crate-wide from `Cargo.toml`.

Also inherited from inro, both optional and **experimental**:

- `pq`: hybrid post-quantum key wrapping. The data key is wrapped for one or
  more X-Wing (X25519 + ML-KEM-768) public keys, and the creator signs the
  wrapped keys with Ed25519 + ML-DSA-65. X-Wing is still an IETF draft and the
  `ml-kem` and `ml-dsa` crates have not been audited; on-disk format 4, used
  only by databases with recipients, may change with no migration path. See
  [`docs/criptografia.md`](docs/criptografia.md) §4.3.
- `ojime`: a typed schema and a small query language over the key-value core,
  with no dependencies. Every statement compiles to exactly one core
  primitive. See [`docs/ojime.md`](docs/ojime.md).

## Licence

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your
option.

Part of the [Syrakon](https://gitlab.com/syrakon) sovereign European data
infrastructure stack.
