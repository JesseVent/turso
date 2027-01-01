use std::process::Command;

/// The paused backend runs a test whose sort writes and reads temporary files.
#[test]
fn the_paused_backend_runs_sql_that_waits_for_its_disk() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sort.sqltest");
    std::fs::write(
        &file,
        "@database :memory:\n@database :temp:\n\ntest sort {\n    PRAGMA cache_size = 5;\n    CREATE TABLE t(a TEXT);\n    INSERT INTO t SELECT printf('%0500d', 5000 - value) FROM generate_series(1, 5000);\n    SELECT count(*), min(a) = printf('%0500d', 0) FROM (SELECT a FROM t ORDER BY a);\n}\nexpect {\n    5000|1\n}\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_sqltest"))
        .arg("run")
        .arg(&file)
        .args(["--backend", "rust-paused"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout.contains("2 passed"), "{stdout}");
}
