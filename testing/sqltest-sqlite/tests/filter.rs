use std::process::{Command, Output};

fn run_with_filter(filter: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("one.sqltest");
    std::fs::write(
        &file,
        "@database :memory:\n\ntest select-one {\n    SELECT 1;\n}\nexpect {\n    1\n}\n",
    )
    .unwrap();
    Command::new(env!("CARGO_BIN_EXE_sqltest"))
        .arg("run")
        .arg(&file)
        .args(["--backend", "rust", "--filter", filter])
        .output()
        .unwrap()
}

#[test]
fn a_filter_that_matches_a_test_runs_it() {
    let output = run_with_filter("select-*");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert!(stdout.contains("1 passed"), "{stdout}");
}

#[test]
fn a_filter_that_matches_no_test_is_an_error() {
    let output = run_with_filter("selct-one");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(!stdout.contains("All tests passed"), "{stdout}");
    assert!(stderr.contains("selct-one"), "{stderr}");
}
