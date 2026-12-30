//! Independent expectations for isolated SQLite files. No repair or top-up
//! is allowed until both the external check and the raw posting checks pass.
use std::{collections::BTreeSet, path::Path};

use libra::internal::ai::memory::{Episode, SourceKind, search_episodes_fts};
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, DbBackend, Statement};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct Fixture {
    pub initial: Vec<Doc>,
    pub changes: [String; 3],
    pub reversed: Vec<Doc>,
    pub reuse: Doc,
    pub page_rows: usize,
    pub large_bytes: usize,
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct Doc {
    pub rowid: i64,
    pub repo: String,
    pub source: String,
    pub id: String,
    pub key: String,
    pub title: String,
    pub body: String,
    pub paths: String,
}

impl Doc {
    pub fn episode(&self) -> Episode {
        let paths = if self.paths.is_empty() {
            vec![]
        } else {
            vec![self.paths.as_bytes()]
        };
        let mut ep =
            super::make_episode(&self.repo, &self.key, 100, &self.title, &self.body, &paths);
        ep.episode_id = self.id.clone();
        ep.source_kind = match self.source.as_str() {
            "commit" => SourceKind::Commit,
            "agent_session" => SourceKind::AgentSession,
            "agent_run" => SourceKind::AgentRun,
            "bridge_operation" => SourceKind::BridgeOperation,
            _ => panic!("unknown fixture source"),
        };
        ep.content_digest = super::content_digest(&ep);
        ep
    }

    fn terms(&self) -> impl Iterator<Item = &str> {
        [&self.title, &self.body, &self.paths]
            .into_iter()
            .flat_map(|s| s.split_ascii_whitespace())
    }
}

pub fn fixture() -> Fixture {
    serde_json::from_str(include_str!("../fixtures/sqr450_fts.json")).unwrap()
}

pub async fn open(path: &Path) -> DatabaseConnection {
    Database::connect(format!("sqlite://{}", path.display()))
        .await
        .unwrap()
}

pub const CHECK: &str =
    "INSERT INTO memory_episode_fts(memory_episode_fts,rank) VALUES('integrity-check',1)";

pub async fn verify(path: &Path, expected: &[Doc], indexed: bool) {
    // The caller has closed every handle. Keep write-style verification off
    // the original, including the cold-search and explicit-rebuild controls.
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("check.db");
    std::fs::copy(path, &copy).unwrap();
    let db = open(&copy).await;
    if indexed {
        db.execute_unprepared(CHECK).await.unwrap();
    } else {
        assert!(
            db.query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT 1 FROM sqlite_schema WHERE name GLOB 'memory_episode_fts*'"
            ))
            .await
            .unwrap()
            .is_none()
        );
    }
    let actual = db.query_all_raw(Statement::from_string(
        DbBackend::Sqlite,
        "SELECT d.rowid,e.repo_id,e.source_kind,d.episode_id,e.source_key,d.title,d.body,d.paths_text \
         FROM memory_episode_search_doc d LEFT JOIN memory_episode e ON e.episode_id=d.episode_id \
         ORDER BY d.rowid",
    )).await.unwrap();
    assert_eq!(actual.len(), expected.len());
    for (row, want) in actual.iter().zip(expected) {
        let text = |i| row.try_get_by_index::<String>(i).unwrap();
        let got = Doc {
            rowid: row.try_get_by_index(0).unwrap(),
            repo: text(1),
            source: text(2),
            id: text(3),
            key: text(4),
            title: text(5),
            body: text(6),
            paths: text(7),
        };
        assert!(got == *want, "document identity or payload mismatch");
    }
    if indexed {
        let f = fixture();
        let terms: BTreeSet<_> = f
            .initial
            .iter()
            .chain(&f.reversed)
            .chain([&f.reuse])
            .flat_map(Doc::terms)
            .chain(f.changes.iter().map(String::as_str))
            .chain(["insertword", "retainedword"])
            .chain(
                expected
                    .iter()
                    .flat_map(Doc::terms)
                    .filter(|term| term.len() <= 256),
            )
            .collect();
        for term in terms {
            let rows = db.query_all_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "SELECT rowid FROM memory_episode_fts WHERE memory_episode_fts MATCH ? ORDER BY rowid",
                [term.into()],
            )).await.unwrap();
            let keys: Vec<i64> = rows
                .iter()
                .map(|r| r.try_get_by_index(0).unwrap())
                .collect();
            let matches = || expected.iter().filter(|d| d.terms().any(|t| t == term));
            assert_eq!(keys, matches().map(|d| d.rowid).collect::<Vec<_>>());
            for repo in ["one", "two"] {
                let hits = search_episodes_fts(&db, repo, term, 100, false)
                    .await
                    .unwrap()
                    .hits;
                let ids: BTreeSet<_> = hits.iter().map(|h| h.episode_id.as_str()).collect();
                assert_eq!(
                    ids,
                    matches()
                        .filter(|d| d.repo == repo)
                        .map(|d| d.id.as_str())
                        .collect()
                );
            }
        }
    }
    db.close().await.unwrap();
}
