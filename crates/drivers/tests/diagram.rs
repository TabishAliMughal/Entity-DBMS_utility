//! The diagram of the sample schema as a real catalog describes it. Leaves `sample.svg` and
//! `sample.png` in the scratch folder for looking at.

mod common;

use dbms_core::diagram::{Notation, Scene};
use dbms_core::*;
use dbms_drivers::SqliteDriver;

#[tokio::test]
async fn every_foreign_key_of_the_sample_is_a_relation() {
    let path = common::scratch("diagram.db");
    let db = SqliteDriver::open(&path, false, true, std::time::Duration::from_secs(10)).await.unwrap();
    for statement in sql::split(Dialect::Sqlite, include_str!("../../../tests/fixtures/sample.sqlite.sql")) {
        db.execute(&statement).await.unwrap();
    }
    let catalog = db.catalog(&Scope::default()).await.unwrap();
    let keys: usize = catalog.schemas.iter().flat_map(|s| &s.tables).map(|t| t.foreign_keys.len()).sum();
    let scene = Scene::from_catalog(&catalog, false);
    assert!(keys > 0);
    assert_eq!(scene.edges.len(), keys);

    std::fs::write(common::scratch("sample.svg"), scene.svg(Notation::CrowsFoot, true)).unwrap();
    std::fs::write(common::scratch("sample.png"), scene.png(Notation::CrowsFoot, true, 1.5).unwrap()).unwrap();
}
