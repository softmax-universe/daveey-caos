#!/usr/bin/env bash
# pack.sh on a store that is read and written all the time: at every moment every object
# can be read, by a reader that started before too, and copies in S3 restore all of them.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
dir=$(mktemp -d)
# Without a background job `kill` fails, which under `set -e` would end the trap there.
trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$dir"' EXIT
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@localhost GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@localhost
export PACK_LEAST=1 PACK_AGE_MINUTES=60
store=$dir/data/git
mkdir "$dir/data" "$dir/bucket"
git init -q --bare "$store"
g() { git --git-dir="$store" "$@"; }
fail() { echo "FAILED: $*" >&2; exit 1; }
all() { git --git-dir="$1" cat-file --batch-all-objects --batch-check | LC_ALL=C sort; }
files() { find "$store/objects" -mindepth 2 -type f -path '*/??/*' | wc -l; }
age() { find "$store/objects" -mindepth 2 -type f -path '*/??/*' -exec touch -c -d '2 days ago' {} +; }
pack() { "$here/pack.sh" "$store" >> "$dir/log" 2>&1 || { cat "$dir/log" >&2; fail "pack.sh"; }; }
write() { # <first> <last>: objects that no ref reaches, but for every tenth
  local i blob tree
  for i in $(seq "$1" "$2"); do
    blob=$( (seq 1 200; echo "$i") | g hash-object -w --stdin)
    tree=$(printf '100644 blob %s\tf%s\n' "$blob" "$i" | g mktree)
    echo "$blob $tree" >> "$dir/written"
    if [ $((i % 10)) = 0 ]; then g update-ref "refs/hidden/$i" "$(g commit-tree -m "$i" "$tree")"; fi
  done
}
write 1 200
head -c 3000000 /dev/urandom | g hash-object -w --stdin > /dev/null

# Young files stay.
pack
[ "$(files)" -gt 400 ] || fail "young files were packed"

# A pack, then no files, then the same objects.
all "$store" > "$dir/want"
age
write 201 210
pack
all "$store" | LC_ALL=C comm -13 - "$dir/want" | grep -q . && fail "lost in the pack"
[ "$(files)" -gt 400 ] || fail "files went in the run that packed them"
pack
[ "$(files)" -lt 40 ] || fail "files stay beside the pack"
all "$store" | LC_ALL=C comm -13 - "$dir/want" | grep -q . && fail "lost with the files"
g fsck --full --no-dangling 2>&1 | grep -v '^notice' && fail "fsck"

# While someone else has the store, a round is skipped.
age
flock "$dir/data/pack.lock" "$here/pack.sh" "$store" | grep -q 'nothing done' || fail "a round was not skipped"

# More than one run may take: the rest goes in the next.
write 211 260
age
left=$(files)
PACK_MOST=30 pack
PACK_MOST=30 pack
[ "$(files)" = $((left - 30)) ] || fail "$(files) of $left files are left after packs of 30"
all "$store" > "$dir/want"
pack
pack
[ "$(files)" -lt 40 ] || fail "files stay beside the packs"
all "$store" | cmp - "$dir/want" || fail "packs in portions have other objects"

# Read and written without a break, over many runs.
export OFFSITE_TARGET=$dir/bucket OFFSITE_STATE=$dir/state OFFSITE_GIT=$store OFFSITE_KEY=$dir/key
age-keygen -o "$OFFSITE_KEY" 2>/dev/null
"$here/offsite.sh" once > /dev/null
coproc reader { git --git-dir="$store" cat-file --batch-check; }
old() { # <hash>: by a reader that began before all the packs
  echo "$1" >&"${reader[1]}"
  read -r answer <&"${reader[0]}"
  case "$answer" in *missing*) fail "an old reader misses an object" ;; esac
}
write 1000 1400 &
writer=$!
(
  while kill -0 $writer 2>/dev/null; do
    cut -d' ' -f1 "$dir/written" | g cat-file --batch-check | grep missing && touch "$dir/missed"
  done
  true
) > /dev/null &
readers=$!
while kill -0 $writer 2>/dev/null; do
  age 2>/dev/null || true
  pack
  for hash in $(shuf -n 20 "$dir/written"); do old "$hash"; done
  "$here/offsite.sh" once > /dev/null 2>&1 || true
done
wait $writer $readers
[ ! -e "$dir/missed" ] || fail "a new reader misses an object"
age
pack
pack
[ "$(files)" = 0 ] || fail "$(files) files are left"
tr ' ' '\n' < "$dir/written" | g cat-file --batch-check | grep missing && fail "lost at the end"
[ "$(ls "$store/objects/pack"/*.idx | wc -l)" -gt 3 ] || fail "too few packs for a test"

# A pack whose index never came, as after a stop at that moment, gets it in the next run,
# and one of which only the .keep came leaves nothing.
idx=$(ls "$store/objects/pack"/*.idx | head -n 1)
all "$store" > "$dir/want"
cp "$idx" "$dir/idx"
rm -f "$idx" "${idx%.idx}.rev"
: > "$store/objects/pack/pack-$(printf '0%.0s' {1..40}).keep"
pack
cmp "$idx" "$dir/idx" || fail "a pack stays without its index"
all "$store" | cmp - "$dir/want" || fail "the pack that got its index has other objects"
[ "$(ls "$store/objects/pack"/*.keep | wc -l)" = "$(ls "$store/objects/pack"/*.pack | wc -l)" ] \
  || fail "a .keep without a pack stays"

# A copy of a packed store, and a chain across the packing, give the same objects.
sleep 1.1
"$here/offsite.sh" once > /dev/null
"$here/offsite.sh" restore "$dir/r/git" > /dev/null 2>&1 || fail "restore"
all "$store" > "$dir/want"
all "$dir/r/git" | cmp - "$dir/want" || fail "the restored store has other objects"

# A start of the stack leaves these packs alone.
packs=$(ls "$store/objects/pack"/*.idx | wc -l)
bash "$here/../../stack/explode-packs" "$store" 2> /dev/null
[ "$(ls "$store/objects/pack"/*.idx | wc -l)" = "$packs" ] || fail "the start took packs apart"

# A pack that has gone bad on the disk: no file of what it has is removed.
write 1500 1505
age
pack
pack=$(ls -t "$store/objects/pack"/*.pack | head -n 1)
chmod +w "$pack"
cp "$pack" "$dir/good"
printf 'XXXX' | dd of="$pack" bs=1 seek=200 conv=notrunc status=none
left=$(files)
if "$here/pack.sh" "$store" > /dev/null 2>&1; then fail "a bad pack went unseen"; fi
[ "$(files)" = "$left" ] || fail "files went although their pack is bad"
cat "$dir/good" > "$pack"
pack
[ "$(files)" = 0 ] || fail "files stay beside a good pack"

# The same when it goes bad after a run that found it whole.
pack=$(ls -S "$store/objects/pack"/*.pack | head -n 1)
hash=$(git show-index < "${pack%.pack}.idx" | sort -n | sed -n '3s/^[0-9]* \([0-9a-f]*\).*/\1/p')
cp "$pack" "$dir/good"
g cat-file --batch-check='%(objecttype)' <<< "$hash" > "$dir/type"
g cat-file "$(cat "$dir/type")" "$hash" > "$dir/object"
offset=$(git show-index < "${pack%.pack}.idx" | sort -n | sed -n '3s/ .*//p')
chmod +w "$pack"
printf 'XXXXXXXX' | dd of="$pack" bs=1 seek=$((offset + 4)) conv=notrunc status=none
file=$store/objects/${hash:0:2}/${hash:2}
git init -q --bare "$dir/other"
git --git-dir="$dir/other" hash-object -w -t "$(cat "$dir/type")" --stdin < "$dir/object" > /dev/null
cp "$dir/other/objects/${hash:0:2}/${hash:2}" "$file"
age
if "$here/pack.sh" "$store" > /dev/null 2>&1; then fail "a pack that went bad later went unseen"; fi
[ -e "$file" ] || fail "the good file of an object went although the pack is bad"
cat "$dir/good" > "$pack"
pack
[ ! -e "$file" ] || fail "a file stays beside a good pack"

# A pack without .keep may go at any start of the stack: no file goes for it.
write 1600 1605
age
g pack-objects -q "$store/objects/pack/pack" < <(tail -n 6 "$dir/written" | tr ' ' '\n') > "$dir/name"
left=$(files)
"$here/pack.sh" "$store" > "$dir/log"
[ "$(files)" = "$left" ] || fail "files went that only a pack without .keep has"
rm -f "$store/objects/pack/pack-$(cat "$dir/name")".*
tr ' ' '\n' < "$dir/written" | g cat-file --batch-check | grep missing && fail "lost with a pack without .keep"
pack
[ "$(files)" = 0 ] || fail "files stay beside their new pack"

# A restore waits for the lock.
flock "$dir/r/pack.lock" sleep 3 &
sleep 0.5
"$here/offsite.sh" restore "$dir/r/git" > "$dir/log" 2>&1 || { cat "$dir/log" >&2; fail "restore"; }
grep -q 'waiting until packing is done' "$dir/log" || fail "a restore did not wait"
wait $!

# What cannot be read is not packed, and nothing is removed.
echo broken | g hash-object -w --stdin > "$dir/hash"
hash=$(cat "$dir/hash")
file=$store/objects/${hash:0:2}/${hash:2}
chmod +w "$file"
echo garbage > "$file"
age
if "$here/pack.sh" "$store" > /dev/null 2>&1; then fail "a broken object was packed"; fi
[ -e "$file" ] || fail "a broken object was removed"
echo "all passed, $(ls "$store/objects/pack"/*.idx | wc -l) packs"
