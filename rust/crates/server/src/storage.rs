//! Storage: the git object database behind `/object`.
//!
//! Objects cross the wire in git's native serialized form,
//! `<type> <size>\0<content>` (uncompressed). The same in-process `gix` repo also
//! backs the compute half, which reads trees/blobs directly via [`fetch_tree`] /
//! [`fetch_blob`] (no HTTP round-trip).

use std::borrow::Cow;

use gix::object::{find::existing::Error as FindError, Kind};

use crate::{Config, HttpError};

/// A git tree entry, owned so it outlives the fetched object bytes.
pub(crate) struct TreeEntry {
    pub(crate) name: String,
    pub(crate) mode: gix::objs::tree::EntryMode,
    pub(crate) oid: gix::ObjectId,
}

/// The object `id`, from its own file or a pack. Use this and [`find_header`], not gix's
/// functions of these names, for what the server answers with.
pub(crate) fn find_object(
    repo: &gix::Repository,
    id: gix::ObjectId,
) -> Result<gix::Object<'_>, FindError> {
    look(repo, || repo.find_object(id))
}

/// The kind and size of the object `id`. See [`find_object`].
pub(crate) fn find_header(
    repo: &gix::Repository,
    id: gix::ObjectId,
) -> Result<gix::odb::find::Header, FindError> {
    look(repo, || repo.find_header(id))
}

/// gix looks at an object's own file before it loads another pack's index, and stops
/// there: at an empty file, which a power cut can leave, and at one that
/// `prod/caosd-fork/pack.sh` removes just then. The object is in a pack all the same.
fn look<T>(
    repo: &gix::Repository,
    find: impl Fn() -> Result<T, FindError>,
) -> Result<T, FindError> {
    let mut found = find();
    // More than once, because gix can stop loading early while another thread loads an
    // index too.
    for _ in 0..3 {
        match found {
            // If a file was removed just then, this search goes on to the packs.
            Err(FindError::NotFound { .. }) => return find(),
            // A search for what is nowhere loads the indexes one after another.
            Err(FindError::Find(_)) => {
                repo.has_object(gix::ObjectId::null(gix::hash::Kind::Sha1));
                found = find();
            }
            Ok(_) => break,
        }
    }
    found
}

/// `GET /object/<hash>` — return the serialized object: git's native
/// `<type> <size>\0<content>` form (uncompressed).
pub(crate) fn get_object(config: &Config, hash: &str) -> Result<Vec<u8>, HttpError> {
    let repo = config.repo.to_thread_local();
    let id = gix::ObjectId::from_hex(hash.as_bytes())
        .map_err(|err| HttpError::new(400, format!("invalid hash: {err}")))?;
    let object = find_object(&repo, id)
        .map_err(|err| HttpError::new(404, format!("object not found: {err}")))?;
    let mut out = format!("{} {}\0", object.kind, object.data.len()).into_bytes();
    out.extend_from_slice(&object.data);
    Ok(out)
}

/// `HEAD /object/<hash>` — 200 if the object is stored, 404 if not, and no body
/// either way. The cheap existence question a client asks before uploading:
/// `caos put` uses it to prune whole subtrees it would otherwise re-send (a
/// stored tree's descendants are stored too — this repo never GCs).
pub(crate) fn head_object(config: &Config, hash: &str) -> Result<Vec<u8>, HttpError> {
    let repo = config.repo.to_thread_local();
    let id = gix::ObjectId::from_hex(hash.as_bytes())
        .map_err(|err| HttpError::new(400, format!("invalid hash: {err}")))?;
    find_header(&repo, id)
        .map_err(|err| HttpError::new(404, format!("object not found: {err}")))?;
    Ok(Vec::new())
}

/// `POST /object/` — store a serialized object (`<type> <size>\0<content>`) and
/// return its hash (hex + `\n`). The type and size come from the body's header.
pub(crate) fn post_object(config: &Config, body: &[u8]) -> Result<Vec<u8>, HttpError> {
    let repo = config.repo.to_thread_local();
    let (kind, content, _) = parse_posted_object(body, true)?;
    let content = check_form(&repo, kind, content)?;
    check_references(&repo, kind, &content, &|_| None)?;
    let id = write(config, kind, &content)
        .map_err(|err| HttpError::new(500, format!("failed to write {kind}: {err}")))?;
    Ok(format!("{id}\n").into_bytes())
}

/// Check what `content` says without looking at the store, and return the bytes
/// to store. A tree is stored in its canonical encoding, so that its hash is a
/// genuine git tree hash. A commit is stored as the *raw* bytes, so that the
/// hash is exactly what the client computed over the bytes it sent.
pub(crate) fn check_form<'a>(
    repo: &gix::Repository,
    kind: Kind,
    content: &'a [u8],
) -> Result<Cow<'a, [u8]>, HttpError> {
    match kind {
        Kind::Blob => Ok(content.into()),
        Kind::Tree => {
            let tree = gix::objs::TreeRef::from_bytes(content, repo.object_hash())
                .map_err(|err| HttpError::new(400, format!("invalid tree: {err}")))?;
            use gix::objs::WriteTo;
            let mut encoded = Vec::with_capacity(content.len());
            tree.write_to(&mut encoded)
                .map_err(|err| HttpError::new(500, format!("failed to encode tree: {err}")))?;
            Ok(encoded.into())
        }
        Kind::Commit => {
            gix::objs::CommitRef::from_bytes(content, repo.object_hash())
                .map_err(|err| HttpError::new(400, format!("invalid commit: {err}")))?;
            crate::commit_check::check(content).map_err(refuse_commit)?;
            Ok(content.into())
        }
        Kind::Tag => Err(HttpError::new(
            400,
            format!("unsupported object type: {kind} (expected blob, tree, or commit)"),
        )),
    }
}

fn refuse_commit(why: &str) -> HttpError {
    HttpError::new(
        400,
        format!("invalid or incomplete commit history; upload its tree and parents first ({why})"),
    )
}

/// Dependencies must precede their owner: check that what `content` (which
/// passed [`check_form`]) references is stored with the right type, or that
/// `staged` knows it. Startup checks the existing store, and Git transfers
/// validate packs before publishing them, so checking direct edges here
/// preserves complete history without walking it on every write.
pub(crate) fn check_references(
    repo: &gix::Repository,
    kind: Kind,
    content: &[u8],
    staged: &dyn Fn(&gix::ObjectId) -> Option<Kind>,
) -> Result<(), HttpError> {
    match kind {
        Kind::Blob | Kind::Tag => Ok(()),
        Kind::Tree => {
            let tree = gix::objs::TreeRef::from_bytes(content, repo.object_hash())
                .map_err(|err| HttpError::new(400, format!("invalid tree: {err}")))?;
            for entry in &tree.entries {
                // A gitlink names a commit in a separate history; Git does not
                // include that history in the containing tree's closure.
                if entry.mode.is_commit() {
                    continue;
                }
                let kind = if entry.mode.is_tree() {
                    Kind::Tree
                } else {
                    Kind::Blob
                };
                require_object(repo, entry.oid.to_owned(), kind, staged)?;
            }
            Ok(())
        }
        Kind::Commit => {
            let commit = gix::objs::CommitRef::from_bytes(content, repo.object_hash())
                .map_err(|err| HttpError::new(400, format!("invalid commit: {err}")))?;
            // What is stored under the id itself, not what a `refs/replace/`
            // ref puts in its place.
            let mut repo = repo.clone();
            repo.objects.ignore_replacements = true;
            let parents = commit.parents().map(|parent| (parent, Kind::Commit));
            for (id, kind) in std::iter::once((commit.tree(), Kind::Tree)).chain(parents) {
                require_object(&repo, id, kind, staged)
                    .map_err(|error| refuse_commit(&error.message))?;
            }
            Ok(())
        }
    }
}

/// Store one object, durably, as a loose object (see [`crate::loose`]).
/// Its references are the caller's to have checked.
fn write(config: &Config, kind: gix::object::Kind, data: &[u8]) -> std::io::Result<gix::ObjectId> {
    crate::loose::write_durable(
        &std::path::Path::new(&config.git_dir).join("objects"),
        kind,
        data,
    )
}

fn require_object(
    repo: &gix::Repository,
    id: gix::ObjectId,
    expected: Kind,
    staged: &dyn Fn(&gix::ObjectId) -> Option<Kind>,
) -> Result<(), HttpError> {
    let stored = || find_header(repo, id).ok().map(|header| header.kind());
    let kind = staged(&id).or_else(stored).ok_or_else(|| {
        HttpError::new(
            400,
            format!("missing {expected} dependency {id}; upload dependencies first"),
        )
    })?;
    if kind != expected {
        return Err(HttpError::new(
            400,
            format!("dependency {id} is {kind}, expected {expected}"),
        ));
    }
    Ok(())
}

/// Split a posted serialized object into its type and content, validating the
/// header (`<type> <size>\0`), and what follows it, which is refused if it is
/// the `last` one.
pub(crate) fn parse_posted_object(
    body: &[u8],
    last: bool,
) -> Result<(Kind, &[u8], &[u8]), HttpError> {
    let nul = body
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| HttpError::new(400, "malformed object: missing NUL after header"))?;
    let header = std::str::from_utf8(&body[..nul])
        .map_err(|_| HttpError::new(400, "malformed object header"))?;
    let content = &body[nul + 1..];
    let (kind, size) = header
        .split_once(' ')
        .ok_or_else(|| HttpError::new(400, "malformed object header: expected '<type> <size>'"))?;
    let size: usize = size
        .parse()
        .map_err(|_| HttpError::new(400, format!("malformed object size: {size:?}")))?;
    if size > content.len() || (last && size != content.len()) {
        return Err(HttpError::new(
            400,
            format!("object size {size} != content length {}", content.len()),
        ));
    }
    let kind = gix::object::Kind::from_bytes(kind.as_bytes())
        .map_err(|_| HttpError::new(400, format!("unknown object type: {kind:?}")))?;
    let (content, rest) = content.split_at(size);
    Ok((kind, content, rest))
}

/// Store a blob in the object database, returning its id. Compute uses this to
/// build the args/request objects for promise sub-runs (see `compute`); the
/// shape matches what a client would POST, so the hashes — and therefore the
/// cache keys — are identical no matter who builds the request.
pub(crate) fn store_git_blob(config: &Config, content: &[u8]) -> Result<gix::ObjectId, String> {
    write(config, gix::object::Kind::Blob, content).map_err(|e| format!("writing blob: {e}"))
}

/// Encode `entries` as a git tree (sorted into git's required order) and store
/// it, returning its id. The server-side counterpart of the client's `post_tree`.
pub(crate) fn store_git_tree(
    config: &Config,
    mut entries: Vec<gix::objs::tree::Entry>,
) -> Result<gix::ObjectId, String> {
    entries.sort();
    let repo = config.repo.to_thread_local();
    for entry in &entries {
        if !entry.mode.is_commit() {
            let kind = if entry.mode.is_tree() {
                gix::object::Kind::Tree
            } else {
                gix::object::Kind::Blob
            };
            require_object(&repo, entry.oid, kind, &|_| None).map_err(|error| error.message)?;
        }
    }
    let tree = gix::objs::Tree { entries };
    use gix::objs::WriteTo;
    let mut data = Vec::new();
    tree.write_to(&mut data)
        .map_err(|e| format!("encoding tree: {e}"))?;
    // Concurrent requests writing the SAME tree both succeed: the loose writer
    // renames identical content over itself (see `loose::write_durable`).
    write(config, gix::object::Kind::Tree, &data).map_err(|e| format!("writing tree: {e}"))
}

/// Fetch and parse a git tree from the in-process object database.
pub(crate) fn fetch_tree(config: &Config, hash: &str) -> Result<Vec<TreeEntry>, String> {
    let (kind, content) = fetch_object(config, hash)?;
    if kind != "tree" {
        return Err(format!("expected tree, got {kind} for {hash}"));
    }
    let tree = gix::objs::TreeRef::from_bytes(&content, gix::hash::Kind::Sha1)
        .map_err(|e| format!("malformed tree {hash}: {e}"))?;
    Ok(tree
        .entries
        .iter()
        .map(|e| TreeEntry {
            name: String::from_utf8_lossy(e.filename).into_owned(),
            mode: e.mode,
            oid: e.oid.to_owned(),
        })
        .collect())
}

/// Fetch a git blob's bytes from the in-process object database.
pub(crate) fn fetch_blob(config: &Config, hash: &str) -> Result<Vec<u8>, String> {
    let (kind, content) = fetch_object(config, hash)?;
    if kind != "blob" {
        return Err(format!("expected blob, got {kind} for {hash}"));
    }
    Ok(content)
}

/// Read a git object from the in-process object database, returning its
/// `(type, content)`.
pub(crate) fn fetch_object(config: &Config, hash: &str) -> Result<(String, Vec<u8>), String> {
    let repo = config.repo.to_thread_local();
    let id = gix::ObjectId::from_hex(hash.as_bytes())
        .map_err(|e| format!("invalid hash {hash}: {e}"))?;
    let object = find_object(&repo, id).map_err(|e| format!("object {hash} not found: {e}"))?;
    Ok((object.kind.to_string(), object.data.clone()))
}
