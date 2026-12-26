#!/usr/bin/env bash
# offsite.sh against a store that is written all the time: every copy has to give a store
# without holes, with exactly the refs of its moment.
set -euo pipefail
tool=$(cd "$(dirname "$0")" && pwd)/offsite.sh
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
export OFFSITE_TARGET=$dir/bucket OFFSITE_STATE=$dir/state OFFSITE_GIT=$dir/store.git
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@localhost GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@localhost
mkdir "$dir/bucket"
export OFFSITE_KEY=$dir/key
age-keygen -o "$OFFSITE_KEY" 2>/dev/null
git init -q --bare "$OFFSITE_GIT"
fail() { echo "FAILED: $*" >&2; exit 1; }
g() { git --git-dir="$OFFSITE_GIT" "$@"; }
step() { # <ref> <text>: one more commit on it
  local blob tree parent
  blob=$(echo "$2" | g hash-object -w --stdin)
  tree=$(printf '100644 blob %s\tf\n' "$blob" | g mktree)
  parent=$(g rev-parse -q --verify "$1" || true)
  g update-ref "$1" "$(g commit-tree ${parent:+-p "$parent"} -m "$2" "$tree")"
}
listing() { git --git-dir="$1" for-each-ref --format='%(objectname) %(refname)'; }
newest() { ls "$dir/bucket" | sort | tail -n 1; }

# Quiet: the first copy is full, the next only what is new, and nothing new makes none.
step refs/heads/a one
"$tool" once
[[ "$(newest)" == *-full.tar.zst.age ]] || fail "the first copy is not full"
sleep 1.1
step refs/cogora/hidden two
g update-ref -d refs/heads/a
"$tool" once
[[ "$(newest)" == *-part.tar.zst.age ]] || fail "the second copy is not a part"
sleep 1.1
"$tool" once
[ "$(ls "$dir/bucket" | wc -l)" = 2 ] || fail "a copy of nothing"
listing "$OFFSITE_GIT" > "$dir/want"
"$tool" restore "$dir/r1.git" > "$dir/log" 2>&1
listing "$dir/r1.git" | cmp - "$dir/want" || fail "other refs"
listing "$dir/r1.git" | grep -q refs/cogora/hidden || fail "the hidden ref is lost"

# No name of a ref in the log, also not of a broken one, nor in the name of a copy.
: > "$OFFSITE_GIT/refs/cogora/broken"
sleep 1.1
step refs/heads/b three
"$tool" once >> "$dir/log" 2>&1 || true
rm "$OFFSITE_GIT/refs/cogora/broken"
ls "$dir/bucket" >> "$dir/log"
if grep refs/ "$dir/log"; then fail "names in the log"; fi

# Written all the time, copied all the time.
(for i in $(seq 1 1000); do step "refs/heads/w$((i % 7))" "$i"; done) &
writer=$!
while kill -0 $writer 2>/dev/null; do "$tool" once > /dev/null; sleep 0.7; done
sleep 1.1
"$tool" once
listing "$OFFSITE_GIT" > "$dir/want"
for name in $( (ls "$dir/bucket" | awk 'NR % 4 == 0'; newest) | sort -u); do
  "$tool" restore "$dir/r-$name.git" "${name:0:15}" > /dev/null || fail "holes as of $name"
done
listing "$dir/r-$(newest).git" | cmp - "$dir/want" || fail "other refs at the end"

# Onto an older store, as a snapshot of the disk is.
cp -a "$dir/r1.git" "$dir/old.git"
git --git-dir="$dir/old.git" update-ref refs/heads/gone "$(cut -d' ' -f1 "$dir/old.git/packed-refs")"
# As a crash may leave an object.
object=$(find "$dir/old.git/objects" -type f | head -n 1)
rm "$object"
: > "$object"
"$tool" restore "$dir/old.git" > /dev/null
sleep 1.1
"$tool" restore "$dir/old.git" > /dev/null || fail "a second restore onto it"
listing "$dir/old.git" | cmp - "$dir/want" || fail "other refs in the older store"

# The same with only the copies since then. A store that lacks more than it says is seen.
have=$(ls "$dir/bucket" | sort | sed -n 6p)
OFFSITE_HAVE=${have:0:15}
"$tool" restore "$dir/part.git" "$OFFSITE_HAVE" > /dev/null
export OFFSITE_HAVE
"$tool" restore "$dir/part.git" > "$dir/log" || fail "with only the copies since then"
listing "$dir/part.git" | cmp - "$dir/want" || fail "other refs with only the copies since then"
[ "$(sort <(cd "$dir/part.git/objects" && find . -type f) | wc -l)" = \
  "$(cd "$OFFSITE_GIT/objects" && find . -type f | wc -l)" ] || fail "objects are missing"
if "$tool" restore "$dir/none.git" > /dev/null 2>&1; then fail "into nothing"; fi
cp -a "$dir/r1.git" "$dir/less.git"
if "$tool" restore "$dir/less.git" > /dev/null 2>&1; then fail "a store that lacks more went unseen"; fi
unset OFFSITE_HAVE

# A copy that could not be sent is in the next one.
sleep 1.1
step refs/heads/late late
if OFFSITE_TARGET=$dir/nowhere "$tool" once 2>/dev/null; then fail "sent to nowhere"; fi
sleep 1.1
"$tool" once > /dev/null
"$tool" restore "$dir/late.git" > /dev/null
git --git-dir="$dir/late.git" rev-parse -q --verify refs/heads/late > /dev/null || fail "lost after a failure"

# Another key opens nothing.
age-keygen -o "$dir/other" 2>/dev/null
if OFFSITE_KEY=$dir/other "$tool" restore "$dir/o.git" > /dev/null 2>&1; then fail "opened with another key"; fi

# A missing part is seen.
mkdir "$dir/holes"
cp "$dir/bucket"/* "$dir/holes/"
rm "$dir/holes/$(ls "$dir/holes" | sort | sed -n 3p)"
if OFFSITE_TARGET=$dir/holes "$tool" restore "$dir/h.git" > /dev/null 2>&1; then fail "a missing part went unseen"; fi

# After a week, a new chain that does not need the old one.
echo 0 > "$OFFSITE_STATE/full"
sleep 1.1
"$tool" once > /dev/null
[[ "$(newest)" == *-full.tar.zst.age ]] || fail "no new full copy"
mkdir "$dir/young"
cp "$dir/bucket/$(newest)" "$dir/young/"
OFFSITE_TARGET=$dir/young "$tool" restore "$dir/young.git" > /dev/null

# A new key: a new chain, which it opens alone.
age-keygen -o "$dir/new" 2>/dev/null
export OFFSITE_KEY=$dir/new
sleep 1.1
"$tool" once > /dev/null
[[ "$(newest)" == *-full.tar.zst.age ]] || fail "no full copy with the new key"
"$tool" restore "$dir/new.git" > /dev/null

# A pack is copied once, however often git gives it a new time. Another one is copied, and
# a copy that could not be sent takes neither for copied. The store comes back with both.
packs() { age --decrypt -i "$OFFSITE_KEY" "$dir/bucket/$1" | zstd -qdc | tar -tf - | grep -c '\.pack$' || true; }
pack() { g rev-list --objects --all | cut -d' ' -f1 | g pack-objects -q "$OFFSITE_GIT/objects/pack/pack" > /dev/null; }
pack
sleep 1.1
if OFFSITE_TARGET=$dir/nowhere "$tool" once 2>/dev/null; then fail "a pack sent to nowhere"; fi
"$tool" once > /dev/null
[ "$(packs "$(newest)")" = 1 ] || fail "a new pack is not in the copy"
touch "$OFFSITE_GIT"/objects/pack/*
: > "$OFFSITE_STATE/seen" # as when the pack is older than the minute that copies overlap
sleep 1.1
step refs/heads/packed four
"$tool" once > /dev/null
[ "$(packs "$(newest)")" = 0 ] || fail "a pack was copied twice"
pack
sleep 1.1
"$tool" once > /dev/null
[ "$(packs "$(newest)")" = 1 ] || fail "the second pack is not alone in the copy"
g prune-packed
"$tool" restore "$dir/packed.git" > /dev/null || fail "holes with packs"
(cd "$OFFSITE_GIT/objects/pack" && sha256sum -- *) | (cd "$dir/packed.git/objects/pack" && sha256sum -c --quiet) ||
  fail "a pack is missing or different"
echo 0 > "$OFFSITE_STATE/full"
sleep 1.1
step refs/heads/meanwhile five
: > "$dir/pack.lock"
flock "$dir/pack.lock" "$tool" once > /dev/null
[[ "$(newest)" == *-part.tar.zst.age ]] || fail "a full copy while files are being removed"
sleep 1.1
"$tool" once > /dev/null
[ "$(packs "$(newest)")" = 2 ] || fail "a full copy without all packs"

# A badly formed tree is no hole. A lost object is one, also beside such a tree.
blob=$(echo twice | g hash-object -w --stdin)
raw=$(sed 's/../\\x&/g' <<< "$blob")
tree=$( (printf '100644 f\0'; printf "$raw"; printf '100644 f\0'; printf "$raw") | g hash-object -t tree -w --stdin --literally)
g update-ref refs/heads/bad "$(g commit-tree -m bad "$tree")"
sleep 1.1
"$tool" once > /dev/null
"$tool" restore "$dir/bad.git" > "$dir/log" 2>&1 || fail "a badly formed tree stops a restore"
grep -q duplicateEntries "$dir/log" || fail "the badly formed tree is not named"
rm "$OFFSITE_GIT/objects/${blob:0:2}/${blob:2}"
echo 0 > "$OFFSITE_STATE/full"
sleep 1.1
"$tool" once > /dev/null
if "$tool" restore "$dir/lost.git" > /dev/null 2>&1; then fail "a lost object went unseen"; fi
echo "all passed, $(ls "$dir/bucket" | wc -l) copies"
