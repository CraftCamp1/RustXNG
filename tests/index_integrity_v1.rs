//! Cross-component data-integrity regressions for indexes, vectors and checkpoints.

use rustxng::crawler::frontier::{PriorityFrontier, scoped_frontier_file, seed_scope_digest};
use rustxng::localindex::vector::{VectorStore, embedding_input, input_fingerprint};
use rustxng::localindex::{LocalIndex, Page};
use tempfile::TempDir;

fn page<'a>(url: &'a str, title: &'a str, body: &'a str) -> Page<'a> {
    Page {
        url,
        title,
        body,
        lang: "en",
        snippet: "",
    }
}

fn vector_hit(index: &LocalIndex, url: &str) -> bool {
    index
        .search_hybrid_vector("nolexicalmatch", Some(&[1.0]), 5, 1.0)
        .unwrap()
        .iter()
        .any(|hit| hit.url == url && hit.semantic.is_some())
}

#[test]
fn vector_fingerprints_ignore_stale_vectors_but_accept_legacy_files() {
    let dir = TempDir::new().unwrap();
    let index_dir = dir.path().join("index");
    let url = "https://example.test/page";
    let original = embedding_input("Fresh", "original semantic text", "original semantic text");
    let fingerprint = input_fingerprint(&original);
    {
        let index = LocalIndex::open_for_write(&index_dir).unwrap();
        index
            .upsert_page(&page(url, "Fresh", "original semantic text"))
            .unwrap();
    }
    VectorStore::save_atomic_with_fingerprints(
        &index_dir,
        &[(url.to_string(), fingerprint, vec![1.0])],
    )
    .unwrap();
    let index = LocalIndex::open(&index_dir).unwrap();
    assert!(
        vector_hit(&index, url),
        "a fresh fingerprinted vector is used"
    );
    assert!(index.verify().unwrap().ok);
    drop(index);

    {
        let index = LocalIndex::open_for_write(&index_dir).unwrap();
        index
            .upsert_page(&page(url, "Fresh", "rewritten semantic text"))
            .unwrap();
    }
    let index = LocalIndex::open(&index_dir).unwrap();
    assert!(
        !vector_hit(&index, url),
        "a vector embedded from the old text must not affect the updated page"
    );
    let report = index.verify().unwrap();
    assert!(report.ok, "{report:?}");
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("no longer match")),
        "{report:?}"
    );
    drop(index);

    // Version-1 files have no fingerprints. They remain usable rather than
    // forcing every operator to re-embed after an upgrade.
    VectorStore::save_atomic(&index_dir, &[(url.to_string(), vec![1.0])]).unwrap();
    let index = LocalIndex::open(&index_dir).unwrap();
    assert!(vector_hit(&index, url), "a legacy vector file still works");
}

#[test]
fn backups_and_restores_preserve_scoped_frontier_checkpoints() {
    let dir = TempDir::new().unwrap();
    let index_dir = dir.path().join("index");
    let backup_dir = dir.path().join("backup");
    {
        let index = LocalIndex::open_for_write(&index_dir).unwrap();
        index
            .upsert_page(&page(
                "https://example.test/page",
                "Page",
                "checkpoint sidecar text",
            ))
            .unwrap();
    }
    let seeds = vec!["https://example.test/page".to_string()];
    let digest = seed_scope_digest(None, &seeds, false);
    let checkpoint = scoped_frontier_file(&digest);
    PriorityFrontier::new(4)
        .save_checkpoint_scoped(&index_dir.join(&checkpoint), &digest)
        .unwrap();

    let index = LocalIndex::open(&index_dir).unwrap();
    let manifest = index.backup(&backup_dir).unwrap();
    assert!(
        manifest.files.iter().any(|file| file.name == checkpoint),
        "the scoped checkpoint is missing from {manifest:?}"
    );
    assert!(backup_dir.join(&checkpoint).is_file());
    drop(index);

    let restored_dir = dir.path().join("restored");
    LocalIndex::restore(&backup_dir, &restored_dir).unwrap();
    assert!(restored_dir.join(&checkpoint).is_file());
    let (_, loaded) =
        PriorityFrontier::load_checkpoint_with_scope(&restored_dir.join(&checkpoint)).unwrap();
    assert_eq!(loaded.as_deref(), Some(digest.as_str()));
}

#[test]
fn verify_rejects_a_malformed_scoped_frontier_checkpoint() {
    let dir = TempDir::new().unwrap();
    let index_dir = dir.path().join("index");
    drop(LocalIndex::open_for_write(&index_dir).unwrap());
    let digest = seed_scope_digest(None, &["https://example.test/".to_string()], false);
    std::fs::write(index_dir.join(scoped_frontier_file(&digest)), "{").unwrap();
    let report = LocalIndex::verify_dir(&index_dir).unwrap();
    assert!(!report.ok, "{report:?}");
    assert!(
        report
            .errors
            .iter()
            .any(|error| error.contains("crawl-frontier-sha256-")),
        "{report:?}"
    );
}
