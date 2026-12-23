//! The Realm backfill tests (`src/realm_backfill_tests.rs`) compile in the
//! operator-run SQL they exercise, which lives outside this crate. Where that
//! file is absent (a Docker build context, a checkout of this crate alone) they
//! are left out rather than breaking the build.

use std::path::Path;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(backfill_sql)");
    println!("cargo::rerun-if-changed=build.rs");
    let sql = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/backfill_realms.sql");
    if sql.is_file() {
        println!("cargo::rerun-if-changed={}", sql.display());
        println!("cargo::rustc-cfg=backfill_sql");
    }
}
