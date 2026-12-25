//! Whether git would accept a commit's bytes: `fsck_commit` of git's `fsck.c`
//! at the strictness `index-pack --strict` uses, where a warning is an error.
//!
//! In this process because it guards every posted commit, and running git for
//! it cost more than storing the commit. The test holds it to what git itself
//! says about many damaged commits.

/// Check a commit's header and identities. The error is git's name for what is
/// wrong. That its tree and parents are stored is not checked here.
pub(crate) fn check(commit: &[u8]) -> Result<(), &'static str> {
    // The header ends at a blank line, or the whole commit is header.
    let header = match commit.windows(2).position(|pair| pair == b"\n\n") {
        Some(end) => &commit[..=end],
        None if commit.ends_with(b"\n") => commit,
        None => return Err("unterminatedHeader"),
    };
    if commit.contains(&0) {
        return Err("nulInCommit");
    }
    let mut lines = header.split_inclusive(|&byte| byte == b'\n').peekable();
    let tree = lines
        .next()
        .and_then(|line| line.strip_prefix(b"tree "))
        .ok_or("missingTree")?;
    if !is_id_line(tree) {
        return Err("badTreeSha1");
    }
    while let Some(parent) = lines.peek().and_then(|line| line.strip_prefix(b"parent ")) {
        if !is_id_line(parent) {
            return Err("badParentSha1");
        }
        lines.next();
    }
    let mut authors = 0;
    while let Some(author) = lines.peek().and_then(|line| line.strip_prefix(b"author ")) {
        check_identity(author)?;
        authors += 1;
        lines.next();
    }
    match authors {
        0 => return Err("missingAuthor"),
        1 => {}
        _ => return Err("multipleAuthors"),
    }
    let committer = lines
        .next()
        .and_then(|line| line.strip_prefix(b"committer "))
        .ok_or("missingCommitter")?;
    check_identity(committer)
}

fn is_id_line(line: &[u8]) -> bool {
    line.len() == 41 && line[40] == b'\n' && line[..40].iter().all(u8::is_ascii_hexdigit)
}

/// `Name <email> 1700000000 +0000\n`.
fn check_identity(line: &[u8]) -> Result<(), &'static str> {
    let bracket = |text: &[u8]| {
        text.iter()
            .position(|byte| b"<>\n".contains(byte))
            .unwrap_or(text.len())
    };
    if line.starts_with(b"<") {
        return Err("missingNameBeforeEmail");
    }
    let name = bracket(line);
    match line.get(name) {
        Some(b'<') => {}
        Some(b'>') => return Err("badName"),
        _ => return Err("missingEmail"),
    }
    if !line[..name].ends_with(b" ") {
        return Err("missingSpaceBeforeEmail");
    }
    let rest = &line[name + 1..];
    let email = bracket(rest);
    if rest.get(email) != Some(&b'>') {
        return Err("badEmail");
    }
    let date = rest[email + 1..]
        .strip_prefix(b" ")
        .ok_or("missingSpaceBeforeDate")?;
    // git has always allowed more spaces here.
    let spaces = date
        .iter()
        .take_while(|byte| matches!(byte, b' ' | b'\t'))
        .count();
    let date = &date[spaces..];
    let digits = date.iter().take_while(|byte| byte.is_ascii_digit()).count();
    if digits == 0 {
        return Err("badDate");
    }
    if digits > 1 && date[0] == b'0' {
        return Err("zeroPaddedDate");
    }
    // git keeps a time as a signed 64-bit number.
    if std::str::from_utf8(&date[..digits]).map_or(true, |date| date.parse::<i64>().is_err()) {
        return Err("badDateOverflow");
    }
    let zone = date[digits..].strip_prefix(b" ").ok_or("badDate")?;
    let is_zone = zone.len() == 6
        && matches!(zone[0], b'+' | b'-')
        && zone[1..5].iter().all(u8::is_ascii_digit)
        && zone[5] == b'\n';
    if is_zone {
        Ok(())
    } else {
        Err("badTimezone")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    /// What git says about each of `commits`, by the command the server used to
    /// run for every posted one: `index-pack --strict` over a pack of just it.
    fn git_accepts(dir: &std::path::Path, commits: &[Vec<u8>]) -> Vec<bool> {
        let git = |args: &[&str], stdin: &[u8]| {
            let mut child = Command::new("git")
                .arg("--git-dir")
                .arg(dir)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let _ = child.stdin.take().unwrap().write_all(stdin);
            child.wait_with_output().unwrap()
        };
        commits
            .iter()
            .map(|commit| {
                let id = git(
                    &[
                        "hash-object",
                        "-t",
                        "commit",
                        "-w",
                        "--literally",
                        "--stdin",
                    ],
                    commit,
                );
                assert!(id.status.success());
                let pack = git(&["pack-objects", "--stdout"], &id.stdout);
                // git cannot even name the tree of some.
                if !pack.status.success() {
                    return false;
                }
                let file = dir.join("one.pack");
                std::fs::write(&file, &pack.stdout).unwrap();
                git(&["index-pack", "--strict", file.to_str().unwrap()], b"")
                    .status
                    .success()
            })
            .collect()
    }

    #[test]
    fn it_agrees_with_git() {
        let dir = std::env::temp_dir().join(format!("caos-commit-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        gix::init_bare(&dir).unwrap();
        let tree = crate::loose::write_durable(&dir.join("objects"), gix::object::Kind::Tree, b"")
            .unwrap();

        let good = format!(
            "tree {tree}\nauthor A U <a@b.c> 1700000000 +0000\n\
             committer C O <c@d.e> 1700000001 -0730\n\nmessage\n"
        );
        let mut commits: Vec<Vec<u8>> = [
            ("", ""),
            ("message\n", ""),
            ("\n\nmessage\n", "\n"),
            ("\n\nmessage\n", ""),
            ("message", "with a \0 in it"),
            ("A U ", ""),
            ("A U ", " "),
            ("A U <", "A U<"),
            ("A U <", "A > U <"),
            ("a@b.c", ""),
            ("a@b.c", "a<b"),
            ("a@b.c>", "a@b.c"),
            ("> 17", ">17"),
            ("> 17", ">  17"),
            ("> 17", "> \t 17"),
            ("> 17", "> \n17"),
            ("> 17", ">\t17"),
            ("> 17", "> -17"),
            ("1700000000", ""),
            ("1700000000", "0"),
            ("1700000000", "00"),
            ("1700000000", "01700000000"),
            ("1700000000", "17e8"),
            ("1700000000", "9223372036854775807"),
            ("1700000000", "9223372036854775808"),
            ("1700000000", "99999999999999999999999"),
            ("+0000", "0000"),
            ("+0000", "+000"),
            ("+0000", "+00000"),
            ("+0000", "+9999"),
            ("+0000", ""),
            (" +0000", ""),
            ("+0000\n", "+0000 \n"),
            ("author", "Author"),
            ("author A U <a@b.c> 1700000000 +0000\n", ""),
            (
                "author A U <a@b.c> 1700000000 +0000\n",
                "author A U <a@b.c> 1700000000 +0000\nauthor A U <a@b.c> 1700000000 +0000\n",
            ),
            ("committer C O <c@d.e> 1700000001 -0730\n", ""),
            ("\n\nmessage", "\nencoding x\ngpgsig a\n b\n\nmessage"),
            ("\nauthor", "\nencoding x\nauthor"),
            ("tree ", "tree"),
            ("tree 4", "tree "),
            ("tree 4b", "tree 4B"),
            ("tree 4", "tree g"),
            ("\nauthor", " \nauthor"),
            ("\nauthor", "\nparent \nauthor"),
            ("\nauthor", "\nparent 123\nauthor"),
        ]
        .iter()
        .map(|(from, to)| good.replacen(from, to, 1).into_bytes())
        .collect();
        // And every single byte of a good one replaced or left out in turn.
        for at in 0..good.len() - "message\n".len() {
            let mut commit = good.clone().into_bytes();
            commit[at] = b" <>\n0+x"[at % 7];
            commits.push(commit);
            let mut commit = good.clone().into_bytes();
            commit.remove(at);
            commits.push(commit);
        }

        // The server parses with gix first, and looks the tree up.
        let accepted = git_accepts(&dir, &commits);
        for (commit, git) in commits.iter().zip(accepted) {
            let tree_line = format!("tree {tree}\n");
            let ours = check(commit).is_ok()
                && commit[..46.min(commit.len())].eq_ignore_ascii_case(tree_line.as_bytes());
            assert_eq!(
                ours,
                git,
                "{:?}: {:?}",
                String::from_utf8_lossy(commit),
                check(commit)
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
