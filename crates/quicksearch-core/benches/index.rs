//! Indexing-path microbenchmarks.
//!
//! Same convention as `benches/search.rs`: each group pairs two ways of
//! doing the same work, measured together.
//!
//! ```text
//! cargo bench -p quicksearch-core --bench index
//! ```

mod corpus;

use divan::Bencher;
use quicksearch_core::{mime, textenc};

fn main() {
    divan::main();
}

/// Compressing an extracted document: pure CPU, done by the writer as each
/// row is stored. `batch_*` measures a whole walk batch of small bodies.
mod zstd_encode {
    use super::*;

    /// Level 3, matching `db/repo.rs`'s `ZSTD_LEVEL`.
    const LEVEL: i32 = 3;

    #[divan::bench(args = corpus::SIZES)]
    fn encode_all(bencher: Bencher, size: usize) {
        let text = corpus::text(size, 4).as_bytes();
        bencher.bench(|| zstd::encode_all(divan::black_box(text), LEVEL).unwrap());
    }

    #[divan::bench(args = corpus::SIZES)]
    fn bulk_reused(bencher: Bencher, size: usize) {
        let text = corpus::text(size, 4).as_bytes();
        let mut enc = zstd::bulk::Compressor::new(LEVEL).unwrap();
        bencher.bench_local(move || enc.compress(divan::black_box(text)).unwrap());
    }

    /// One walk batch of typical documents. All compression together is about
    /// 4% of the writer's CPU in a cold run over source files.
    const BATCH: usize = 500;

    #[divan::bench]
    fn batch_encode_all(bencher: Bencher) {
        let text = corpus::text(1 << 10, 4).as_bytes();
        bencher.bench(|| {
            (0..BATCH)
                .map(|_| {
                    zstd::encode_all(divan::black_box(text), LEVEL)
                        .unwrap()
                        .len()
                })
                .sum::<usize>()
        });
    }

    #[divan::bench]
    fn batch_bulk_reused(bencher: Bencher) {
        let text = corpus::text(1 << 10, 4).as_bytes();
        let mut enc = zstd::bulk::Compressor::new(LEVEL).unwrap();
        bencher.bench_local(move || {
            (0..BATCH)
                .map(|_| enc.compress(divan::black_box(text)).unwrap().len())
                .sum::<usize>()
        });
    }
}

/// What a small text file costs between the MIME sniff and the decode:
/// `classify` runs twice on identical bytes, and stays that way. The calls
/// pass different `truncated` flags and disagree at a mid-sequence EOF, and
/// the redundancy is under 1% of a cold run; re-measure here before coupling
/// the layers to share a verdict.
mod text_pipeline {
    use super::*;
    use std::path::Path;

    #[divan::bench]
    fn sniff_then_decode(bencher: Bencher) {
        let head = corpus::text_head();
        let path = Path::new("/tmp/bench/notes.txt");
        bencher.bench(|| {
            let looks = textenc::looks_like_text(divan::black_box(head));
            let text = textenc::decode_text(head.to_vec(), path, false).unwrap();
            (looks, text.len())
        });
    }

    #[divan::bench]
    fn sniff_only(bencher: Bencher) {
        let head = corpus::text_head();
        bencher.bench(|| textenc::looks_like_text(divan::black_box(head)));
    }

    /// Includes the `head.to_vec()` made only because `decode_text` takes
    /// ownership.
    #[divan::bench]
    fn decode_only(bencher: Bencher) {
        let head = corpus::text_head();
        let path = Path::new("/tmp/bench/notes.txt");
        bencher.bench(|| textenc::decode_text(divan::black_box(head).to_vec(), path, false));
    }
}

/// The MIME sniff, once per new or changed file. It allocates nothing, and on
/// a text head it takes about 120 ns against 2.5–3.3 µs for the text
/// classifier that follows ([`text_pipeline`]): not where to look for time.
mod mime_sniff {
    use super::*;
    use std::path::Path;

    #[divan::bench]
    fn text_head(bencher: Bencher) {
        let head = corpus::text_head();
        let path = Path::new("/tmp/bench/notes.txt");
        bencher.bench(|| mime::guess_mime_from_head(path, divan::black_box(head)));
    }

    #[divan::bench]
    fn binary_head(bencher: Bencher) {
        let head = corpus::binary_head();
        let path = Path::new("/tmp/bench/blob.bin");
        bencher.bench(|| mime::guess_mime_from_head(path, divan::black_box(head)));
    }

    /// No extension, so the sniff falls through to magic bytes and the text
    /// classifier.
    #[divan::bench]
    fn no_extension(bencher: Bencher) {
        let head = corpus::text_head();
        let path = Path::new("/tmp/bench/LICENSE");
        bencher.bench(|| mime::guess_mime_from_head(path, divan::black_box(head)));
    }
}

/// `repo::update_file_basic`'s state narrowing: an NA→NA update, the whole
/// of a re-run over a text-free tree, pays one statement instead of four.
/// `clear_always` clears unconditionally, the control that must not move
/// between builds; `narrowed` is the shipped function. NA→NA is idempotent,
/// so iterations are stable without re-seeding. DONE→PENDING is not benched:
/// it clears in both shapes, so there is nothing to regress.
mod update_narrowing {
    use super::*;
    use quicksearch_core::db::repo::{self, NewFile};
    use quicksearch_core::mime::FileType;
    use quicksearch_core::testutil::Scratch;
    use rusqlite::{params, Connection, OptionalExtension};

    const ROWS: usize = 1000;

    fn new_file(name: &str) -> NewFile<'_> {
        NewFile {
            name,
            parent: "/b/",
            size: 7,
            mtime: 7,
            mime: None,
            ftype: FileType::EMPTY,
            hash: None,
            needs_content: false,
        }
    }

    fn seeded_na(tag: &str) -> (Scratch, Connection) {
        let (dir, p) = Scratch::db(tag);
        let mut conn =
            quicksearch_core::db::open_or_recreate(p.to_str().unwrap(), &Default::default())
                .unwrap();
        let tx = conn.transaction().unwrap();
        let names: Vec<String> = (0..ROWS).map(|i| format!("f{:04}.txt", i)).collect();
        for name in &names {
            repo::insert_file(&tx, &new_file(name)).unwrap().unwrap();
        }
        tx.commit().unwrap();
        (dir, conn)
    }

    #[divan::bench]
    fn clear_always(bencher: Bencher) {
        let (_dir, mut conn) = seeded_na("bench-update-old");
        let names: Vec<String> = (0..ROWS).map(|i| format!("f{:04}.txt", i)).collect();
        bencher.bench_local(move || {
            let tx = conn.transaction().unwrap();
            for name in &names {
                let f = new_file(name);
                let id: i64 = tx
                    .prepare_cached(
                        "UPDATE files
                            SET size = ?1, mtime = ?2, hash = ?3, mime = ?4, type = ?5,
                                content_state = ?6
                          WHERE parent = ?7 AND name = ?8
                      RETURNING id",
                    )
                    .unwrap()
                    .query_row(
                        params![
                            f.size as i64,
                            f.mtime as i64,
                            f.hash,
                            f.mime,
                            f.ftype.bits() as i64,
                            repo::STATE_NA,
                            f.parent,
                            f.name,
                        ],
                        |r| r.get(0),
                    )
                    .optional()
                    .unwrap()
                    .unwrap();
                repo::remove_content_for_id(&tx, id).unwrap();
                tx.prepare_cached("DELETE FROM failed_files WHERE file_id = ?1")
                    .unwrap()
                    .execute([id])
                    .unwrap();
            }
            tx.commit().unwrap();
        });
    }

    #[divan::bench]
    fn narrowed(bencher: Bencher) {
        let (_dir, mut conn) = seeded_na("bench-update-new");
        let names: Vec<String> = (0..ROWS).map(|i| format!("f{:04}.txt", i)).collect();
        bencher.bench_local(move || {
            let tx = conn.transaction().unwrap();
            for name in &names {
                repo::update_file_basic(&tx, &new_file(name))
                    .unwrap()
                    .unwrap();
            }
            tx.commit().unwrap();
        });
    }
}

/// Storing one text: the row's claim, FTS5's insert, the compressed body and
/// the totals, with the commit where FTS5 writes its segment. Real source
/// text, because [`corpus::text`]'s 27 words hold few distinct trigrams.
/// `stock` writes through [`open_existing`](quicksearch_core::db::open_existing),
/// whose tokenizer is FTS5's own; `shipped` through the indexer's connection.
mod fts_insert {
    use super::*;
    use quicksearch_core::db::repo::{self, DocEncoder, NewFile};
    use quicksearch_core::mime::FileType;
    use quicksearch_core::testutil::Scratch;
    use rusqlite::Connection;

    const TEXT: &str = concat!(
        include_str!("../src/db/repo.rs"),
        include_str!("../src/search/fuzzy.rs"),
        include_str!("../src/platform.rs"),
        include_str!("../src/extract/office.rs"),
        include_str!("../src/config/mod.rs"),
        include_str!("../src/coordinator/inner.rs"),
    );

    /// A small note, a source file, and `maximum_text_size`.
    const SIZES: [usize; 3] = [200, 12 << 10, 256 << 10];
    const _: () = assert!(TEXT.len() > SIZES[2]);
    /// Text per transaction, about: many small documents or one large one.
    const PER_TX: usize = 512 << 10;

    /// `len` bytes of [`TEXT`] from a different place for each `i`.
    fn text(i: usize, len: usize) -> &'static str {
        let start = TEXT.ceil_char_boundary(i * 7919 % (TEXT.len() - len));
        &TEXT[start..TEXT.floor_char_boundary(start + len)]
    }

    fn insert(bencher: Bencher, len: usize, shipped: bool) {
        let docs = (PER_TX / len).clamp(1, 500);
        let mut enc = DocEncoder::new().unwrap();
        bencher
            .with_inputs(|| {
                let (dir, p) = Scratch::db("bench-fts-insert");
                let p = p.to_str().unwrap().to_string();
                let mut conn: Connection =
                    quicksearch_core::db::open_or_recreate(&p, &Default::default()).unwrap();
                let tx = conn.transaction().unwrap();
                for i in 0..docs {
                    let name = format!("f{i:04}.rs");
                    let row = NewFile {
                        name: &name,
                        parent: "/b/",
                        size: len as u64,
                        mtime: 7,
                        mime: Some("text/plain"),
                        ftype: FileType::TEXT,
                        hash: None,
                        needs_content: true,
                    };
                    repo::insert_file(&tx, &row).unwrap().unwrap();
                }
                tx.commit().unwrap();
                if !shipped {
                    drop(conn);
                    conn = quicksearch_core::db::open_existing(&p, true).unwrap();
                }
                (dir, conn)
            })
            .bench_local_values(|(dir, mut conn)| {
                let tx = conn.transaction().unwrap();
                for i in 0..docs {
                    let text = text(i, len);
                    let body = enc.body(text).unwrap();
                    assert!(repo::store_pending_text(&tx, i as i64 + 1, text, body).unwrap());
                }
                tx.commit().unwrap();
                // Returned so that closing and deleting stay outside the clock.
                (conn, dir)
            });
    }

    #[divan::bench(args = SIZES)]
    fn stock(bencher: Bencher, len: usize) {
        insert(bencher, len, false);
    }

    #[divan::bench(args = SIZES)]
    fn shipped(bencher: Bencher, len: usize) {
        insert(bencher, len, true);
    }
}

/// Watcher events for a directory of files, applied in one transaction as the
/// coordinator applies a slice of its queue.
mod directory_event {
    use super::*;
    use quicksearch_core::config::Config;
    use quicksearch_core::extract::sandbox::KillMark;
    use quicksearch_core::incremental::{remove_path, upsert_path, Applied, Budget};
    use quicksearch_core::scope::Scope;
    use quicksearch_core::testutil::{set_mtime, Scratch};
    use rusqlite::Transaction;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant, UNIX_EPOCH};

    const FILES: usize = 500;

    /// A tree of [`FILES`] text files, an empty index scoped to it, and what
    /// an event is applied with.
    struct Fixture {
        conn: rusqlite::Connection,
        config: Config,
        scope: Scope,
        cancel: AtomicBool,
        tree: PathBuf,
        files: Vec<PathBuf>,
        _dir: Scratch,
    }

    impl Fixture {
        fn new(tag: &str) -> Fixture {
            let (dir, db) = Scratch::db(tag);
            let tree = db.with_file_name("tree");
            std::fs::create_dir_all(&tree).unwrap();
            let files: Vec<PathBuf> = (0..FILES)
                .map(|i| tree.join(format!("f{:04}.txt", i)))
                .collect();
            for file in &files {
                std::fs::write(file, corpus::text(1 << 10, 4)).unwrap();
            }
            // An event outside every root writes nothing, so the tree is one.
            let mut config = Config::default();
            config.paths.indexing_paths = vec![tree.to_string_lossy().into_owned()];
            let db = db.to_str().unwrap();
            Fixture {
                conn: quicksearch_core::db::open_or_recreate(db, &Default::default()).unwrap(),
                scope: Scope::from_config(&config).unwrap(),
                config,
                cancel: AtomicBool::new(false),
                tree,
                files,
                _dir: dir,
            }
        }

        fn upsert(&self, tx: &Transaction<'_>, path: &Path, walk: bool) -> Applied {
            let budget = Budget {
                deadline: Instant::now() + Duration::from_secs(3600),
                cancel: &self.cancel,
                kills: KillMark::now(),
                resumed: false,
                after: None,
            };
            upsert_path(tx, path, walk, &self.config, &self.scope, &budget).unwrap()
        }

        /// The tree's own event, in one transaction.
        fn apply(&self, walk: bool) -> Applied {
            let tx = self.conn.unchecked_transaction().unwrap();
            let applied = self.upsert(&tx, &self.tree, walk);
            tx.commit().unwrap();
            applied
        }

        /// Give every file the mtime `tick` seconds past a fixed time.
        fn redate(&self, tick: u64) {
            let at = UNIX_EPOCH + Duration::from_secs(1_700_000_000 + tick);
            for file in &self.files {
                set_mtime(file, at).unwrap();
            }
        }
    }

    /// Every file unchanged: a re-sent `Create`, the live view re-checking
    /// what it shows. Nothing is written, so the cost is whatever it reads to
    /// learn that; the full walk's answer is one `stat` per file.
    #[divan::bench]
    fn unchanged(bencher: Bencher) {
        let fx = Fixture::new("bench-unchanged-event");
        fx.apply(true);
        bencher.bench_local(|| fx.apply(true));
    }

    /// The same directory's own `Modify`: a `chmod`, a `touch`, an xattr, one
    /// of the directory events a `chmod -R` sends, and on Windows any change
    /// among its entries. Its files report their own changes, so it walks
    /// nothing: about 761 ns median, against 1.16 ms to walk the tree as a
    /// `Create` does ([`unchanged`]).
    #[divan::bench]
    fn modified(bencher: Bencher) {
        let fx = Fixture::new("bench-modified-event");
        fx.apply(true);
        bencher.bench_local(|| fx.apply(false));
    }

    /// A new directory of files: an unpack or a clone.
    #[divan::bench]
    fn created(bencher: Bencher) {
        bencher
            .with_inputs(|| Fixture::new("bench-created-event"))
            .bench_local_values(|fx| {
                fx.apply(true);
                fx
            });
    }

    /// The same directory with every file's mtime moved on before each run,
    /// so each event rewrites all of its rows and their text: a checkout or
    /// an unpack, where commit and FTS5 segment costs add up per file. The
    /// walk visits files in the order it first indexed them, so rowids
    /// ascend: FTS5's best case. [`changed_shuffled`] is the other.
    #[divan::bench]
    fn changed(bencher: Bencher) {
        let fx = Fixture::new("bench-changed-event");
        fx.apply(true);
        let mut tick = 0u64;
        bencher
            .with_inputs(|| {
                tick += 1;
                fx.redate(tick);
            })
            .bench_local_values(|()| fx.apply(true));
    }

    /// The same rewrite as one event per file, in no useful order: what a
    /// checkout sends, and the order the coordinator's hashed queue keeps.
    #[divan::bench]
    fn changed_shuffled(bencher: Bencher) {
        let fx = Fixture::new("bench-shuffled-event");
        fx.apply(true);
        let mut tick = 0u64;
        bencher
            .with_inputs(|| {
                tick += 1;
                fx.redate(tick);
            })
            .bench_local_values(|()| {
                let tx = fx.conn.unchecked_transaction().unwrap();
                // Coprime with FILES, so every file comes up once.
                for i in 0..FILES {
                    fx.upsert(&tx, &fx.files[i * 211 % FILES], true);
                }
                tx.commit().unwrap();
            });
    }

    /// Every file deleted, one event each: an `rm` of files the index knows.
    #[divan::bench]
    fn removed(bencher: Bencher) {
        bencher
            .with_inputs(|| {
                let fx = Fixture::new("bench-removed-event");
                fx.apply(true);
                for file in &fx.files {
                    std::fs::remove_file(file).unwrap();
                }
                fx
            })
            .bench_local_values(|fx| {
                let tx = fx.conn.unchecked_transaction().unwrap();
                for file in &fx.files {
                    remove_path(&tx, file, false).unwrap();
                }
                tx.commit().unwrap();
                fx
            });
    }
}
