//! Running a test with a stderr that cannot be written: `/dev/full` fails
//! every write to it.

use std::process::Command;

/// Run `body` in a process of its own whose stderr is `/dev/full`, and fail if
/// it fails. `module` is the caller's `module_path!()` and `test` its name.
///
/// A process of its own because libtest captures `eprintln!`, and stderr is
/// shared by every test in this one.
pub(crate) fn run(module: &str, test: &str, body: impl FnOnce()) {
    const CHILD: &str = "CAOS_TEST_UNWRITABLE_STDERR";
    if std::env::var_os(CHILD).is_some() {
        return body();
    }
    let (_, module) = module.split_once("::").unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .args([&format!("{module}::{test}"), "--exact", "--nocapture"])
        .env(CHILD, "1")
        .stderr(std::fs::File::create("/dev/full").unwrap())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && stdout.contains("1 passed"),
        "{stdout}"
    );
}
