//! A switch for the minutes before a restart: while the file `drain` lies beside the
//! git dir, the server starts no new work for callers. What runs goes on, with all the
//! jobs that it starts itself, and so does everything about objects and refs.
//!
//! A restart loses the calls that are open. So the operator makes the file, waits until
//! `GET /runner/pools` shows no jobs, restarts, and removes the file. The refusal is a 503
//! that says that nothing was started, so whoever gets it may send the same call again.

use std::path::Path;

use crate::HttpError;

/// Fails while the server takes no new work.
pub(crate) fn check(git_dir: &str) -> Result<(), HttpError> {
    match std::fs::symlink_metadata(Path::new(git_dir).with_file_name("drain")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        // Also if it cannot be read: a caller who is refused loses nothing.
        _ => Err(HttpError::new(
            503,
            "restarting soon: nothing was started. Send the same call again in a minute.",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_beside_the_store_stops_new_work() {
        let dir = std::env::temp_dir().join(format!("caos-drain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let git_dir = dir.join("git").to_string_lossy().into_owned();
        assert!(check(&git_dir).is_ok());
        std::fs::write(dir.join("drain"), "").unwrap();
        assert_eq!(check(&git_dir).unwrap_err().status(), 503);
        std::fs::remove_file(dir.join("drain")).unwrap();
        assert!(check(&git_dir).is_ok());
        std::fs::remove_dir(&dir).unwrap();
    }
}
