//! The server-held secret store (SPEC.md, "Secrets"): one tree per
//! SecretReaderKey in `secrets.git`, replaced by a signed push.
//!
//! `secrets.git` is never linked to the main object database — no alternates,
//! no fetch endpoint, nothing a worker can name — and keeps no reflog, so a
//! pruned value is gone.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use caos_world::secrets::{self as fmt, Reader};
use ed25519_dalek::{Signature, VerifyingKey};

use crate::compute::status_within;
use crate::{Config, HttpError};

/// One push at a time: the sequence check and the ref update are one step.
static PUSH: Mutex<()> = Mutex::new(());

/// A secret as the server holds it.
#[derive(Clone, Debug)]
pub(crate) struct Stored {
    pub(crate) name: String,
    pub(crate) entropy: String,
    pub(crate) value: String,
    pub(crate) readers: Vec<Reader>,
    /// The trees the push approved: each tool a `reader:@@=` names, as the
    /// server evaluated it when `secrets-push` asked, and any written by hand.
    pub(crate) trees: Vec<String>,
}

/// `secrets.git` beside the main repository.
pub(crate) fn default_dir(git_dir: &str) -> String {
    Path::new(git_dir)
        .with_file_name("secrets.git")
        .to_string_lossy()
        .into_owned()
}

/// Create `secrets.git` if absent and assert the settings it relies on.
pub(crate) fn init(dir: &str) -> Result<(), String> {
    if gix::open(dir).is_err() {
        git(None, &["init", "-q", "--bare", dir])?;
    }
    git(Some(dir), &["config", "core.logAllRefUpdates", "false"])?;
    git(Some(dir), &["config", "gc.auto", "0"])?;
    std::fs::create_dir_all(sequence_dir(dir))
        .map_err(|e| format!("creating {}: {e}", sequence_dir(dir).display()))
}

/// `POST /secrets/push`: verify, store, replace the key's tree, prune.
pub(crate) fn push_endpoint(
    config: &Config,
    request: &mut tiny_http::Request,
) -> Result<Vec<u8>, HttpError> {
    let header = |name: &'static str| {
        request
            .headers()
            .iter()
            .find(|h| h.field.equiv(name))
            .map(|h| h.value.as_str().to_string())
            .ok_or_else(|| HttpError::new(400, format!("missing {name}")))
    };
    let reader_key = header(fmt::PUSH_KEY_HEADER)?;
    let sequence: u64 = header(fmt::PUSH_SEQUENCE_HEADER)?
        .parse()
        .map_err(|_| HttpError::new(400, "sequence is not a number"))?;
    let signature = header(fmt::PUSH_SIGNATURE_HEADER)?;
    if !fmt::is_reader_key(&reader_key) {
        return Err(HttpError::new(400, "not a SecretReaderKey"));
    }
    let verifying = unhex::<32>(&reader_key)
        .and_then(|bytes| VerifyingKey::from_bytes(&bytes).ok())
        .ok_or_else(|| HttpError::new(400, "not an ed25519 public key"))?;
    let signature = unhex::<64>(&signature)
        .map(|bytes| Signature::from_bytes(&bytes))
        .ok_or_else(|| HttpError::new(400, "signature is not 128 hex characters"))?;
    let mut body = Vec::new();
    std::io::Read::read_to_end(request.as_reader(), &mut body)?;
    let secrets = parse_body(&body).map_err(|e| HttpError::new(400, e))?;

    let dir = &config.secrets_git;
    let tree = store(
        dir,
        &reader_key,
        &verifying,
        &signature,
        sequence,
        &secrets,
        || prune(&mut prune_command(dir), PRUNE_TIMEOUT),
    )?;
    Ok(format!("{tree}\n").into_bytes())
}

/// The part of a push done under the lock: write the tree, check the signature
/// and sequence, move the key's ref, prune. Returns the tree's oid.
fn store(
    dir: &str,
    reader_key: &str,
    verifying: &VerifyingKey,
    signature: &Signature,
    sequence: u64,
    secrets: &[(fmt::Spec, String)],
    mut prune: impl FnMut(),
) -> Result<String, HttpError> {
    // Held across the write too: a prune must never see another push's
    // objects before its ref does.
    let _guard = PUSH.lock().unwrap_or_else(|e| e.into_inner());
    let tree = write_tree(dir, secrets).map_err(|e| HttpError::new(500, e))?;
    let message = fmt::push_message(reader_key, &tree, sequence);
    let verified = verifying.verify_strict(&message, signature).is_ok();
    if verified {
        let last = last_sequence(dir, reader_key).map_err(|e| HttpError::new(500, e))?;
        if sequence <= last {
            prune();
            return Err(HttpError::new(
                409,
                format!("sequence {sequence} is not after {last}: an old push cannot be replayed"),
            ));
        }
        git(
            Some(dir),
            &["update-ref", &format!("refs/keys/{reader_key}"), &tree],
        )
        .map_err(|e| HttpError::new(500, e))?;
        std::fs::write(sequence_dir(dir).join(reader_key), format!("{sequence}\n"))
            .map_err(|e| HttpError::new(500, format!("recording the sequence: {e}")))?;
    }
    // Always, so a refused push leaves nothing behind either.
    prune();
    if !verified {
        return Err(HttpError::new(403, "signature does not verify"));
    }
    eprintln!("secrets: {reader_key} now holds tree {tree}");
    Ok(tree)
}

/// A SecretReaderKey that holds secrets, and the tree it resolved to.
pub(crate) struct Held {
    pub(crate) key: String,
    pub(crate) tree: String,
}

/// The secrets under each SecretReaderKey, merged, with each key that holds
/// any. A name under two keys is an error; an unknown key holds nothing.
pub(crate) fn load(config: &Config, keys: &[String]) -> Result<(Vec<Stored>, Vec<Held>), String> {
    let dir = &config.secrets_git;
    let mut merged: Vec<Stored> = Vec::new();
    let mut trees = Vec::new();
    for key in keys {
        if !fmt::is_reader_key(key) {
            return Err(format!("{key:?} is not a SecretReaderKey"));
        }
        let Some(tree) = resolve_key(dir, key)? else {
            continue;
        };
        for secret in read_tree(dir, &tree)? {
            if merged.iter().any(|s| s.name == secret.name) {
                return Err(format!(
                    "secret {:?} is defined under two keys",
                    secret.name
                ));
            }
            merged.push(secret);
        }
        trees.push(Held {
            key: key.clone(),
            tree,
        });
    }
    Ok((merged, trees))
}

fn parse_body(body: &[u8]) -> Result<Vec<(fmt::Spec, String)>, String> {
    let json: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("body is not JSON: {e}"))?;
    let object = json.as_object().ok_or("body is not a JSON object")?;
    let mut secrets = Vec::new();
    for (name, entry) in object {
        let field = |key: &str| {
            entry
                .get(key)
                .and_then(|v| v.as_str())
                .ok_or_else(|| format!("secret {name:?} has no {key}"))
        };
        let spec = fmt::parse_spec(name, field(fmt::PUSHED_SPEC)?)?;
        if spec.name != *name || spec.value.is_some() {
            return Err(format!(
                "secret {name:?}: a pushed spec names no name and no value"
            ));
        }
        secrets.push((spec, field(fmt::PUSHED_VALUE)?.to_string()));
    }
    Ok(secrets)
}

/// Store the push as `<name>/{spec,value}` and return the tree's oid.
fn write_tree(dir: &str, secrets: &[(fmt::Spec, String)]) -> Result<String, String> {
    use gix::objs::tree::{Entry, EntryKind};
    let repo = gix::open(dir).map_err(|e| format!("opening {dir}: {e}"))?;
    let blob = |bytes: &[u8]| {
        repo.write_blob(bytes)
            .map(|id| id.detach())
            .map_err(|e| format!("writing a blob: {e}"))
    };
    let tree = |mut entries: Vec<Entry>| {
        entries.sort();
        repo.write_object(gix::objs::Tree { entries })
            .map(|id| id.detach())
            .map_err(|e| format!("writing a tree: {e}"))
    };
    let mut top = Vec::new();
    for (spec, value) in secrets {
        let entries = vec![
            Entry {
                mode: EntryKind::Blob.into(),
                filename: fmt::PUSHED_SPEC.into(),
                oid: blob(spec.render_pushed().as_bytes())?,
            },
            Entry {
                mode: EntryKind::Blob.into(),
                filename: fmt::PUSHED_VALUE.into(),
                oid: blob(value.as_bytes())?,
            },
        ];
        top.push(Entry {
            mode: EntryKind::Tree.into(),
            filename: spec.name.as_str().into(),
            oid: tree(entries)?,
        });
    }
    Ok(tree(top)?.to_string())
}

fn read_tree(dir: &str, tree: &str) -> Result<Vec<Stored>, String> {
    let repo = gix::open(dir).map_err(|e| format!("opening {dir}: {e}"))?;
    let entries = |oid: gix::ObjectId| -> Result<Vec<(String, gix::ObjectId)>, String> {
        let object = repo
            .find_object(oid)
            .map_err(|e| format!("secret tree {oid}: {e}"))?;
        let tree = object
            .try_into_tree()
            .map_err(|e| format!("secret tree {oid}: {e}"))?;
        let decoded = tree
            .decode()
            .map_err(|e| format!("secret tree {oid}: {e}"))?;
        Ok(decoded
            .entries
            .iter()
            .map(|e| (e.filename.to_string(), e.oid.to_owned()))
            .collect())
    };
    let blob = |oid: gix::ObjectId| -> Result<String, String> {
        let object = repo
            .find_object(oid)
            .map_err(|e| format!("secret blob {oid}: {e}"))?;
        String::from_utf8(object.data.clone()).map_err(|e| format!("secret blob {oid}: {e}"))
    };
    let root = gix::ObjectId::from_hex(tree.as_bytes()).map_err(|e| format!("{tree}: {e}"))?;
    let mut out = Vec::new();
    for (name, oid) in entries(root)? {
        let parts = entries(oid)?;
        let part = |key: &str| -> Result<gix::ObjectId, String> {
            parts
                .iter()
                .find(|(n, _)| n == key)
                .map(|(_, oid)| *oid)
                .ok_or_else(|| format!("secret {name:?} has no {key}"))
        };
        let spec = fmt::parse_spec(&name, &blob(part(fmt::PUSHED_SPEC)?)?)?;
        out.push(Stored {
            name: name.clone(),
            entropy: spec.entropy.unwrap_or_default(),
            value: blob(part(fmt::PUSHED_VALUE)?)?,
            readers: spec.readers,
            trees: spec.trees,
        });
    }
    Ok(out)
}

fn resolve_key(dir: &str, key: &str) -> Result<Option<String>, String> {
    let output = git_in(dir)
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("refs/keys/{key}^{{tree}}"))
        .output()
        .map_err(|e| format!("running git: {e}"))?;
    match output.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        )),
        Some(1) => Ok(None),
        _ => Err(format!(
            "resolving refs/keys/{key}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

fn sequence_dir(dir: &str) -> PathBuf {
    Path::new(dir).join("caos-sequence")
}

fn last_sequence(dir: &str, key: &str) -> Result<u64, String> {
    match std::fs::read_to_string(sequence_dir(dir).join(key)) {
        Ok(text) => text
            .trim()
            .parse()
            .map_err(|_| format!("corrupt sequence for {key}: {text:?}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(format!("reading the sequence for {key}: {e}")),
    }
}

/// `secrets.git` holds only a few small objects, so a prune still running after
/// this long is taken to be hung.
const PRUNE_TIMEOUT: Duration = Duration::from_secs(60);

/// Drops every object no key's ref reaches. It inherits stderr: a pipe nothing
/// reads until it exits could fill and stall it.
fn prune_command(dir: &str) -> Command {
    let mut command = git_in(dir);
    command
        .args(["prune", "--expire=now"])
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

/// Run a prune, killing and reaping it at `limit`, so none outlives the push
/// lock its caller holds. A failure only delays it to the next push, so it is
/// logged rather than returned.
fn prune(command: &mut Command, limit: Duration) {
    match status_within(command, limit) {
        Ok(Some(status)) if status.success() => {}
        Ok(Some(status)) => eprintln!("secrets: prune failed: {status}"),
        Ok(None) => eprintln!(
            "secrets: prune killed after {}s without finishing",
            limit.as_secs()
        ),
        Err(e) => eprintln!("secrets: prune failed: {e}"),
    }
}

/// A `git` command run in `dir`, trusting it whatever its owner.
///
/// `secrets.git` is often a bind mount owned by another UID than the one the
/// server runs as. `gix::open` does not check ownership, but git itself does
/// (`safe.directory`) and refuses with `fatal: not in a git directory`, which
/// crash-looped the server at boot. `-c safe.directory=<dir>` trusts exactly
/// this directory and nothing else.
fn git_in(dir: &str) -> Command {
    let mut command = Command::new("git");
    command
        .args(["-c", &format!("safe.directory={dir}")])
        .args(["-C", dir]);
    command
}

fn git(dir: Option<&str>, args: &[&str]) -> Result<(), String> {
    let mut command = match dir {
        Some(dir) => git_in(dir),
        None => Command::new("git"),
    };
    let output = command
        .args(args)
        .output()
        .map_err(|e| format!("running git {args:?}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, readers: &str) -> (fmt::Spec, String) {
        let spec = fmt::parse_spec(name, &format!("entropy=0123456789abcdef\n{readers}")).unwrap();
        (spec, format!("value-of-{name}"))
    }

    #[test]
    fn a_written_tree_reads_back_and_prunes_what_it_replaced() {
        let tmp = std::env::temp_dir().join(format!(
            "caos-secret-store-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        let dir = tmp.join("secrets.git");
        let dir = dir.to_str().unwrap();
        init(dir).unwrap();
        let key = "a".repeat(64);

        let first = write_tree(dir, &[spec("gh", "reader:@=x session=c\n")]).unwrap();
        git(
            Some(dir),
            &["update-ref", &format!("refs/keys/{key}"), &first],
        )
        .unwrap();
        let read = read_tree(dir, &first).unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].value, "value-of-gh");
        assert_eq!(read[0].entropy, "0123456789abcdef");

        let second = write_tree(dir, &[spec("npm", "")]).unwrap();
        git(
            Some(dir),
            &["update-ref", &format!("refs/keys/{key}"), &second],
        )
        .unwrap();
        prune(&mut prune_command(dir), PRUNE_TIMEOUT);
        assert!(
            read_tree(dir, &first).is_err(),
            "the replaced tree must be gone"
        );
        assert_eq!(resolve_key(dir, &key).unwrap(), Some(second));
        assert_eq!(resolve_key(dir, &"b".repeat(64)).unwrap(), None);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn git_trusts_the_secrets_dir_with_safe_directory() {
        let command = git_in("/state/secrets.git");
        let args: Vec<_> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "-c",
                "safe.directory=/state/secrets.git",
                "-C",
                "/state/secrets.git"
            ]
        );
    }

    #[test]
    fn init_succeeds_on_an_existing_bare_repo() {
        let tmp = std::env::temp_dir().join(format!(
            "caos-secret-init-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        let dir = tmp.join("secrets.git");
        let dir = dir.to_str().unwrap();
        init(dir).unwrap();
        // A second boot against the repo that now exists.
        init(dir).unwrap();
        assert!(Path::new(dir).join("caos-sequence").is_dir());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    const SLEEPER_ENV: &str = "CAOS_TEST_PRUNE_SLEEPER";

    /// Not a test by itself: the prune that never returns, below.
    #[test]
    fn sleeper() {
        if std::env::var_os(SLEEPER_ENV).is_some() {
            std::thread::sleep(Duration::from_secs(600));
        }
    }

    #[test]
    fn a_prune_that_hangs_or_fails_does_not_block_pushes() {
        use ed25519_dalek::{Signer, SigningKey};

        let tmp = std::env::temp_dir().join(format!(
            "caos-secret-prune-{}-{:?}",
            std::process::id(),
            std::time::Instant::now()
        ));
        let dir = tmp.join("secrets.git");
        let dir = dir.to_str().unwrap();
        init(dir).unwrap();
        let signing = SigningKey::from_bytes(&[7; 32]);
        let key = "a".repeat(64);
        let secrets = [spec("gh", "")];
        let tree = write_tree(dir, &secrets).unwrap();
        let push = |sequence: u64, mut command: Command, limit: Duration| {
            let signature = signing.sign(&fmt::push_message(&key, &tree, sequence));
            store(
                dir,
                &key,
                &signing.verifying_key(),
                &signature,
                sequence,
                &secrets,
                || prune(&mut command, limit),
            )
            .ok()
        };

        let mut hung = Command::new(std::env::current_exe().unwrap());
        hung.args(["--exact", "secret_store::tests::sleeper"])
            .env(SLEEPER_ENV, "1");
        let started = std::time::Instant::now();
        assert_eq!(push(1, hung, Duration::from_secs(1)), Some(tree.clone()));
        let elapsed = started.elapsed();
        // At least the limit, or the sleeper never ran.
        assert!(elapsed >= Duration::from_secs(1) && elapsed < Duration::from_secs(60));

        let failing = prune_command(tmp.join("absent").to_str().unwrap());
        assert_eq!(push(2, failing, PRUNE_TIMEOUT), Some(tree.clone()));
        assert_eq!(
            push(3, prune_command(dir), PRUNE_TIMEOUT),
            Some(tree.clone())
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
