//! Several objects and refs in one request: `POST /objects` and `POST /read`
//! (design/batch-requests.md).
//!
//! A step of a coglet stores some ten objects and moves one ref to them, and
//! begins by reading a ref and the objects behind it. One request each is a
//! round trip each, and several flushes for every object. These two do such a
//! step in one round trip apiece. They add nothing that `/object` and `/ref`
//! cannot do, and an older server answers them with 404, so a client can fall
//! back.
//!
//! Both bodies, and the answer of `/read`, are one line of JSON and then
//! objects back to back, each as `/object` has it: `<type> <size>\0<content>`.
//! The size says where the next one begins.
//!
//! THE NAME OF A REF CAN BE A SECRET. No error here names one, but for those of
//! `mod refs` about a ref that the caller named, and none is logged.

use std::collections::{HashMap, HashSet};
use std::io::Read;

use gix::object::Kind;
use gix::ObjectId;
use serde::Deserialize;
use serde_json::json;

use crate::refs::{self, Value};
use crate::{loose, storage, Config, HttpError};

/// The largest body that `/objects` takes, and about the most that `/read`
/// answers.
const MAX_BYTES: usize = 128 << 20;

/// The largest body of `/read`, which has only names and hashes.
const MAX_QUESTION_BYTES: usize = 1 << 20;

/// The most blobs `/read` looks at for one ref.
const MAX_BLOBS: usize = 4096;

fn read_body(request: &mut tiny_http::Request, max: usize) -> Result<Vec<u8>, HttpError> {
    let too_large = || HttpError::new(413, format!("a request has at most {max} bytes"));
    if request.body_length().is_some_and(|length| length > max) {
        return Err(too_large());
    }
    let mut body = Vec::with_capacity(request.body_length().unwrap_or(0));
    request
        .as_reader()
        .take(max as u64 + 1)
        .read_to_end(&mut body)?;
    if body.len() > max {
        return Err(too_large());
    }
    Ok(body)
}

pub(crate) fn store_endpoint(
    config: &Config,
    request: &mut tiny_http::Request,
) -> Result<Vec<u8>, HttpError> {
    store(config, &read_body(request, MAX_BYTES)?)
}

pub(crate) fn read_endpoint(
    config: &Config,
    request: &mut tiny_http::Request,
) -> Result<Vec<u8>, HttpError> {
    read(config, &read_body(request, MAX_QUESTION_BYTES)?)
}

/// `POST /objects`: store all objects of `body`, then move the refs that its
/// first line names, if any (`{"updates": [...]}`, as `POST /ref` takes them).
///
/// Objects may refer to each other, in any order, and to stored ones. All are
/// checked first, and a bad one is a 400 with nothing stored. The refs move
/// when every object is durable. A stale expectation is a 409: no ref moved,
/// and the objects stay stored.
///
/// The answer has a line with the hash of each object, in the order sent, and
/// then what `POST /ref` answers.
fn store(config: &Config, body: &[u8]) -> Result<Vec<u8>, HttpError> {
    let end = body
        .iter()
        .position(|&byte| byte == b'\n')
        .ok_or_else(|| HttpError::new(400, "the body must begin with a line of JSON"))?;
    let first: serde_json::Value = serde_json::from_slice(&body[..end])
        .map_err(|e| HttpError::new(400, format!("the first line must be JSON: {e}")))?;
    let fields = first
        .as_object()
        .ok_or_else(|| HttpError::new(400, "the first line must be a JSON object"))?;
    if fields.keys().any(|key| key != "updates") {
        return Err(HttpError::new(
            400,
            "the first line may only have \"updates\"",
        ));
    }
    let updates = match fields.get("updates") {
        Some(list) => refs::parse_updates(list)?,
        None => Vec::new(),
    };

    let repo = config.repo.to_thread_local();
    let mut objects = Vec::new();
    let mut kinds: HashMap<ObjectId, Kind> = HashMap::new();
    let mut answer = String::new();
    let mut rest = &body[end + 1..];
    while !rest.is_empty() {
        let (kind, content, after) = storage::parse_posted_object(rest, false)?;
        rest = after;
        let content = storage::check_form(&repo, kind, content)?;
        let id = gix::objs::compute_hash(repo.object_hash(), kind, &content)
            .map_err(|e| HttpError::new(500, format!("hashing a {kind}: {e}")))?;
        answer.push_str(&format!("{id}\n"));
        kinds.insert(id, kind);
        objects.push((kind, content));
    }
    let staged = |id: &ObjectId| kinds.get(id).copied();
    for (kind, content) in &objects {
        storage::check_references(&repo, *kind, content, &staged)?;
    }
    for update in &updates {
        if let Value::Oid(oid) = &update.new {
            let sent = ObjectId::from_hex(oid.as_bytes())
                .ok()
                .and_then(|id| staged(&id));
            refs::require_commit(&repo, oid, sent)?;
        }
    }

    let batch: Vec<(Kind, &[u8])> = objects
        .iter()
        .map(|(kind, content)| (*kind, content.as_ref()))
        .collect();
    let stored = loose::write_batch(
        &std::path::Path::new(&config.git_dir).join("objects"),
        &batch,
    )
    .map_err(|e| HttpError::new(500, format!("storing objects: {e}")))?;
    let moved = if updates.is_empty() {
        Ok(())
    } else {
        refs::set_many_after(&config.git_dir, &repo, &updates, &|| stored.sync())
    };
    // Also when no ref moved: the caller may count on the objects.
    stored.sync()?;
    moved?;
    answer.push_str(&refs::moved(&updates));
    Ok(answer.into_bytes())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
    refs: Vec<Wanted>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wanted {
    name: String,
    /// Objects the caller has. For a commit, also its tree and what is directly
    /// in that.
    #[serde(default)]
    have: Vec<String>,
    /// Send the blobs directly in the commit's tree that are at most this big.
    #[serde(default)]
    blobs_upto: Option<u64>,
}

/// `POST /read` with `{"refs": [{"name", "have": [<hash>...], "blobs_upto"}]}`:
/// what each ref holds, and with it the commit, its tree, and the small blobs
/// directly in that tree.
///
/// The answer's first line is `{"refs": [<hash or "absent">...]}`, in the order
/// asked. The objects follow, each at most once. LEFT OUT are those the caller
/// has, larger blobs, and any over the limits here, so a caller reads what it
/// misses from `/object`.
fn read(config: &Config, body: &[u8]) -> Result<Vec<u8>, HttpError> {
    let question: Question = serde_json::from_slice(body)
        .map_err(|e| HttpError::new(400, format!("POST /read wants a JSON object: {e}")))?;
    for wanted in &question.refs {
        refs::validate_name(&wanted.name)?;
    }
    let repo = config.repo.to_thread_local();
    let mut values = Vec::new();
    let mut objects: Vec<u8> = Vec::new();
    let mut sent: HashSet<ObjectId> = HashSet::new();
    let mut room = MAX_BYTES;
    for wanted in &question.refs {
        let value = refs::read(&config.git_dir, &wanted.name)?;
        values.push(value.text().to_string());
        let Value::Oid(oid) = value else { continue };
        let mut has: HashSet<ObjectId> = HashSet::new();
        for hash in &wanted.have {
            let id = ObjectId::from_hex(hash.as_bytes())
                .map_err(|_| HttpError::new(400, "\"have\" must be a list of hashes"))?;
            has.insert(id);
            // One that is not stored, or no commit, says no more than itself.
            if let Some((tree, entries)) = root_of(&repo, id) {
                has.insert(tree);
                has.extend(entries.into_iter().map(|(id, _)| id));
            }
        }
        let commit = ObjectId::from_hex(oid.as_bytes())
            .map_err(|e| HttpError::new(500, format!("the ref holds no hash: {e}")))?;
        let Some((tree, entries)) = root_of(&repo, commit) else {
            // A ref that a git push made can hold something else.
            continue;
        };
        // How many bytes that added to the answer.
        let mut send = |id: ObjectId| -> Result<usize, HttpError> {
            if has.contains(&id) || !sent.insert(id) {
                return Ok(0);
            }
            let object = storage::get_object(config, &id.to_string())?;
            objects.extend(&object);
            Ok(object.len())
        };
        let known = send(commit)? + send(tree)?;
        room = room.saturating_sub(known);
        let Some(upto) = wanted.blobs_upto else {
            continue;
        };
        let blobs = entries.into_iter().filter(|(_, is_blob)| *is_blob);
        for (id, _) in blobs.take(MAX_BLOBS) {
            let size = storage::find_header(&repo, id).map_or(u64::MAX, |header| header.size());
            if size <= upto && size <= room as u64 {
                room = room.saturating_sub(send(id)?);
            }
        }
    }
    let mut answer = json!({ "refs": values }).to_string().into_bytes();
    answer.push(b'\n');
    answer.extend(objects);
    Ok(answer)
}

/// The tree of the commit `id`, and what is directly in it: each entry's id, and
/// whether it is a blob. `None` if `id` is not a stored commit.
fn root_of(repo: &gix::Repository, id: ObjectId) -> Option<(ObjectId, Vec<(ObjectId, bool)>)> {
    let commit = storage::find_object(repo, id)
        .ok()?
        .try_into_commit()
        .ok()?;
    let tree = commit.tree_id().ok()?.detach();
    let tree = storage::find_object(repo, tree)
        .ok()?
        .try_into_tree()
        .ok()?;
    let entries = tree
        .iter()
        .filter_map(Result::ok)
        .map(|entry| (entry.object_id(), entry.mode().is_blob_or_symlink()))
        .collect();
    Some((tree.id, entries))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const REF: &str = "refs/cogora/private/secret/head";

    /// A server's config over a new store, removed when dropped.
    struct Store(Config, std::path::PathBuf);

    impl Store {
        fn new() -> Store {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "caos-batch-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let config = Config {
                registry_push_url: String::new(),
                registry_pull_host: String::new(),
                redis_addr: "127.0.0.1:1".into(),
                cache_namespace: String::new(),
                trace_root: String::new(),
                git_dir: dir.to_str().unwrap().into(),
                secrets_git: String::new(),
                blacklist: String::new(),
                repo: gix::init_bare(&dir).unwrap().into_sync(),
            };
            Store(config, dir)
        }

        fn store(
            &self,
            first: serde_json::Value,
            objects: &[&Object],
        ) -> Result<String, HttpError> {
            let mut body = format!("{first}\n").into_bytes();
            for object in objects {
                body.extend(&object.raw);
            }
            store(&self.0, &body).map(|answer| String::from_utf8(answer).unwrap())
        }

        /// The ref values of an answer, and the ids of its objects.
        fn read(&self, question: serde_json::Value) -> (Vec<String>, Vec<String>) {
            let answer = read(&self.0, question.to_string().as_bytes())
                .unwrap_or_else(|error| panic!("{}", error.message()));
            let end = answer.iter().position(|&byte| byte == b'\n').unwrap();
            let first: serde_json::Value = serde_json::from_slice(&answer[..end]).unwrap();
            let values = serde_json::from_value(first["refs"].clone()).unwrap();
            let mut ids = Vec::new();
            let mut rest = &answer[end + 1..];
            while !rest.is_empty() {
                let (kind, content, after) = storage::parse_posted_object(rest, false).unwrap();
                ids.push(object(kind, content).id);
                rest = after;
            }
            (values, ids)
        }

        /// As after a start of the server: no pack's index is loaded.
        fn reopen(&mut self) {
            self.0.repo = gix::open(&self.1).unwrap().into_sync();
        }

        fn has(&self, object: &Object) -> bool {
            storage::head_object(&self.0, &object.id).is_ok()
        }

        /// Everything in `objects/`, temporary files too.
        fn files(&self) -> usize {
            std::fs::read_dir(self.1.join("objects"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| !path.ends_with("info") && !path.ends_with("pack"))
                .map(|path| std::fs::read_dir(path).map_or(1, |files| files.count()))
                .sum()
        }
    }

    impl Drop for Store {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.1);
        }
    }

    struct Object {
        id: String,
        raw: Vec<u8>,
    }

    fn object(kind: Kind, content: &[u8]) -> Object {
        let id = gix::objs::compute_hash(gix::hash::Kind::Sha1, kind, content).unwrap();
        let mut raw = format!("{kind} {}\0", content.len()).into_bytes();
        raw.extend(content);
        Object {
            id: id.to_string(),
            raw,
        }
    }

    fn blob(content: &str) -> Object {
        object(Kind::Blob, content.as_bytes())
    }

    fn tree(entries: &[(&str, &str, &Object)]) -> Object {
        let mut content = Vec::new();
        for (mode, name, entry) in entries {
            content.extend(format!("{mode} {name}\0").as_bytes());
            content.extend(ObjectId::from_hex(entry.id.as_bytes()).unwrap().as_slice());
        }
        object(Kind::Tree, &content)
    }

    fn commit(tree: &Object, parents: &[&Object]) -> Object {
        let parents: String = parents
            .iter()
            .map(|p| format!("parent {}\n", p.id))
            .collect();
        let who = "t <t@caos> 1700000000 +0000";
        let text = format!(
            "tree {}\n{parents}author {who}\ncommitter {who}\n\nstep\n",
            tree.id
        );
        object(Kind::Commit, text.as_bytes())
    }

    fn to(value: &Object, expected: &str) -> serde_json::Value {
        json!({"updates": [{"name": REF, "value": value.id, "expected": expected}]})
    }

    #[test]
    fn a_step_is_stored_and_its_ref_moved_in_one_request() {
        let store = Store::new();
        let (a, b) = (blob("a"), blob("b"));
        let below = tree(&[("100644", "b", &b)]);
        let root = tree(&[("100644", "a", &a), ("40000", "below", &below)]);
        let first = commit(&root, &[]);
        // The parent comes last, and one object twice.
        let answer = store
            .store(to(&first, "absent"), &[&first, &root, &a, &below, &b, &a])
            .unwrap_or_else(|error| panic!("{}", error.message()));
        let ids = [&first, &root, &a, &below, &b, &a].map(|object| object.id.as_str());
        assert_eq!(answer, format!("{}\n{REF} {}\n", ids.join("\n"), first.id));
        assert_eq!(store.files(), 5);

        // The next step refers to what is stored, and may send some of it again.
        let second = commit(&root, &[&first]);
        store
            .store(to(&second, &first.id), &[&second, &root])
            .unwrap();
        assert_eq!(refs::read(&store.0.git_dir, REF).unwrap().text(), second.id);

        let fsck = std::process::Command::new("git")
            .args(["--git-dir", &store.0.git_dir, "fsck", "--strict"])
            .output()
            .unwrap();
        assert!(fsck.status.success(), "{fsck:?}");

        // Objects without a ref, and neither.
        let c = blob("c");
        assert_eq!(
            store.store(json!({}), &[&c]).unwrap(),
            format!("{}\n", c.id)
        );
        assert_eq!(store.store(json!({"updates": []}), &[]).unwrap(), "");
    }

    /// As a power cut can leave them: gix stops at an empty file, and doesn't look
    /// into a pack that it hasn't loaded yet.
    #[test]
    fn an_empty_file_does_not_hide_a_packed_object() {
        let mut store = Store::new();
        let a = blob("a");
        let root = tree(&[("100644", "a", &a)]);
        let first = commit(&root, &[]);
        store
            .store(to(&first, "absent"), &[&a, &root, &first])
            .unwrap();
        let packed = std::process::Command::new("git")
            .args(["--git-dir", &store.0.git_dir, "repack", "-q", "-a"])
            .output()
            .unwrap();
        assert!(packed.status.success(), "{packed:?}");
        for object in [&a, &root, &first] {
            let file = store.1.join("objects").join(&object.id[..2]);
            let file = file.join(&object.id[2..]);
            std::fs::remove_file(&file).unwrap();
            std::fs::write(&file, b"").unwrap();
        }
        for object in [&a, &root, &first] {
            store.reopen();
            let read = storage::get_object(&store.0, &object.id);
            assert_eq!(
                read.unwrap_or_else(|e| panic!("{}", e.message())),
                object.raw
            );
            store.reopen();
            assert!(store.has(object));
        }
        store.reopen();
        let question = json!({"refs": [{"name": REF, "have": [], "blobs_upto": 100}]});
        assert_eq!(store.read(question).1.len(), 3);
        // As the parent and the tree of what is stored next.
        store.reopen();
        let next = commit(&root, &[&first]);
        store.store(to(&next, &first.id), &[&next]).unwrap();
    }

    #[test]
    fn nothing_is_stored_if_anything_is_wrong() {
        let store = Store::new();
        let (a, b) = (blob("a"), blob("b"));
        let root = tree(&[("100644", "a", &a)]);
        let good = commit(&root, &[]);
        let short = Object {
            id: String::new(),
            raw: b"blob 9\0short".to_vec(),
        };
        let bad_author = object(
            Kind::Commit,
            format!("tree {}\nauthor t\ncommitter t\n\nx", root.id).as_bytes(),
        );
        for (first, objects) in [
            // A tree without its blob, one that calls a blob a tree, a commit
            // without its parent.
            (json!({}), vec![&b, &root]),
            (json!({}), vec![&a, &tree(&[("40000", "a", &a)])]),
            (json!({}), vec![&a, &root, &commit(&root, &[&good])]),
            (json!({}), vec![&a, &root, &bad_author]),
            (json!({}), vec![&a, &short]),
            (json!({}), vec![&a, &object(Kind::Tag, b"x")]),
            // Refs to a tree and to nothing, one of git's names, and a typo.
            (to(&root, "absent"), vec![&a, &root]),
            (to(&good, "absent"), vec![&a, &root]),
            (
                json!({"updates": [{"name": "refs/a..b", "value": good.id}]}),
                vec![&a],
            ),
            (json!({"update": []}), vec![&a]),
            (json!([]), vec![&a]),
        ] {
            let error = store.store(first.clone(), &objects).unwrap_err();
            assert_eq!(error.status, 400, "{first}: {}", error.message());
            assert_eq!(store.files(), 0, "{first}: {}", error.message());
        }
        assert_eq!(super::store(&store.0, b"{}").unwrap_err().status, 400);
        assert_eq!(super::store(&store.0, b"").unwrap_err().status, 400);
    }

    #[test]
    fn a_stale_ref_does_not_move_and_the_objects_stay() {
        let store = Store::new();
        let a = blob("a");
        let root = tree(&[("100644", "a", &a)]);
        let (one, two) = (commit(&root, &[]), blob("two"));
        store.store(to(&one, "absent"), &[&a, &root, &one]).unwrap();
        let next = commit(&root, &[&one]);
        let mut both = to(&next, &one.id);
        let other = json!({"name": "refs/other", "value": next.id, "expected": one.id});
        both["updates"].as_array_mut().unwrap().push(other);
        let error = store.store(both, &[&next, &two]).unwrap_err();
        assert_eq!(error.status, 409);
        assert_eq!(refs::read(&store.0.git_dir, REF).unwrap().text(), one.id);
        assert!(store.has(&next) && store.has(&two));
    }

    #[test]
    fn a_read_sends_the_ref_with_what_the_caller_lacks() {
        let store = Store::new();
        let (a, b, big) = (blob("a"), blob("b"), blob(&"x".repeat(100)));
        let below = tree(&[("100644", "b", &b)]);
        let root = tree(&[
            ("100644", "a", &a),
            ("40000", "below", &below),
            ("100644", "big", &big),
        ]);
        let first = commit(&root, &[]);
        store
            .store(to(&first, "absent"), &[&a, &b, &big, &below, &root, &first])
            .unwrap();

        let ask = |have: &[&Object], upto: Option<u64>| {
            let have: Vec<_> = have.iter().map(|object| &object.id).collect();
            store.read(json!({"refs": [{"name": REF, "have": have, "blobs_upto": upto}]}))
        };
        let answer = |objects: &[&Object]| {
            let ids = objects.iter().map(|object| object.id.clone()).collect();
            (vec![first.id.clone()], ids)
        };
        assert_eq!(ask(&[], None), answer(&[&first, &root]));
        assert_eq!(ask(&[], Some(99)), answer(&[&first, &root, &a]));
        assert_eq!(ask(&[], Some(100)), answer(&[&first, &root, &a, &big]));
        assert_eq!(ask(&[&a, &root], Some(100)), answer(&[&first, &big]));
        assert_eq!(ask(&[&first], Some(100)), answer(&[]));
        // Unknown to the store: ignored.
        assert_eq!(ask(&[&blob("?")], None), answer(&[&first, &root]));

        // After a step, only what is new; and nothing twice for two refs.
        let c = blob("c");
        let next_root = tree(&[("100644", "a", &a), ("100644", "c", &c)]);
        let second = commit(&next_root, &[&first]);
        store
            .store(to(&second, &first.id), &[&c, &next_root, &second])
            .unwrap();
        let of = |name: &str| json!({"name": name, "have": [first.id], "blobs_upto": 100});
        let (values, ids) = store.read(json!({"refs": [of("refs/none"), of(REF), of(REF)]}));
        assert_eq!(values, ["absent", &second.id, &second.id]);
        assert_eq!(ids, [second.id, next_root.id, c.id]);
    }

    #[test]
    fn a_question_that_is_wrong_is_refused_without_the_name() {
        let store = Store::new();
        std::fs::create_dir_all(store.1.join("refs/cogora/private/secret")).unwrap();
        std::fs::write(store.1.join("refs/cogora/link"), format!("ref: {REF}\n")).unwrap();
        std::fs::write(store.1.join(REF), "damaged").unwrap();
        for (question, status) in [
            (json!({"refs": [{"name": "refs/cogora/link"}]}), 500),
            (json!({"refs": [{"name": "refs/keys/x"}]}), 400),
            (json!({"refs": [{"name": "refs/a", "blob_upto": 1}]}), 400),
            (json!({}), 400),
        ] {
            let error = read(&store.0, question.to_string().as_bytes()).unwrap_err();
            assert_eq!(error.status, status, "{question}: {}", error.message());
            assert!(
                !error.message().contains("secret/head"),
                "{}",
                error.message()
            );
        }
    }
}
