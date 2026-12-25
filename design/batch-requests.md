# Several objects and refs in one request

A step of a coglet reads a ref and the objects behind it, stores some ten new
objects (a few blobs, a few trees, a commit), and moves the ref. With `/object`
and `/ref` that is a request for each, one after the other, because a tree is
only accepted once its entries are stored. Each stored object is flushed to disk
on its own. `POST /objects` and `POST /read` do each half of a step in one
request.

They add nothing that `/object` and `/ref` cannot do. An older server answers
both with 404, so a client can fall back. `crates/server/src/batch.rs` is the
implementation. Like `/object` and `/ref`, they pass a server ticket's filter and
not a runner-only one (`crates/caos-iroh/src/filter.rs`).

## `POST /objects`

The body is one line of JSON, a newline, and the objects back to back, each as
`POST /object/` takes it. The size in an object's header says where the next one
begins.

```
{"updates":[{"name":"refs/x","expected":"<hash>","value":"<hash>"}]}\n
blob 5\0helloblob 3\0abctree 66\0...commit 170\0...
```

`updates` is what `POST /ref` takes (`design/refs.md`). It may be left out, and so
may the objects. No other key is allowed.

The answer has the hash of each object on a line of its own, in the order sent,
and then a line `<ref> <value>` for each update, as `POST /ref` answers.

- Objects may refer to each other in any order, and to stored objects.
- All objects are checked before any is stored, by the rules of `POST /object/`.
  400: something is wrong with one, or with the updates. Nothing was stored and no
  ref moved.
- 409: a ref does not hold what was expected. No ref moved. The objects ARE
  stored, so the client can move the ref with `POST /ref` after it has looked.
- 413: the body has more than 128 MiB.
- 200: every object is durable, and every ref moved.

## `POST /read`

```
{"refs":[{"name":"refs/x","have":["<hash>"],"blobs_upto":16384}]}
```

For each ref: what it holds, the commit it holds, that commit's tree, and the
blobs directly in that tree of at most `blobs_upto` bytes. Without `blobs_upto`
no blobs are sent. `have` lists objects that the caller has. For a commit, that
includes its tree and everything directly in the tree, so a caller that has the
last commit gets only what changed.

The answer's first line is `{"refs":["<hash>"]}`, with `"absent"` for a ref that
does not exist, in the order asked. The objects follow back to back, in the same
form as above, each at most once.

THE ANSWER CAN LEAVE OBJECTS OUT: those the caller has, blobs over the size,
blobs past the first 4,096 of a tree, and blobs that would make the answer larger
than 128 MiB. A caller reads what it misses from `GET /object/<hash>`. The refs
are read one after the other, not at one moment.

## A ref never names an object that a crash could lose

An object is written to a temporary file, renamed into place, and flushed
together with its directory. The flushes used to come one object at a time. A
batch writes all files, asks the kernel to start writing all of them, and then
flushes each. The file system then commits them together, which for 64 files
took 1 ms in place of 8.6 ms.

The order is what keeps the rule, and it is the same as for single requests:

1. The objects' files are flushed, then renamed, then their directories are
   flushed.
2. The refs' lock files are written and flushed, and the refs are compared under
   their locks.
3. Only then are the refs renamed into place.

Steps 1 and 2 may overlap, but step 3 waits for both. If the flush of an object
fails, no ref moves.

## Names of refs

A ref's name can be the secret that gives access to it. The names are in the
body and not in the URL, neither request logs one, and an error names a ref only
if the caller named it.
