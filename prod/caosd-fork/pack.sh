#!/usr/bin/env bash
# Puts the old single files of the server's git store together into packs, while the
# server runs. Each object is a file of its own, at least one block on the disk and one
# entry of the file system, and each tool call of an agent leaves dozens for good.
#
#   caos-pack <git dir>
#
# Nothing is lost: every object stays, also one that no ref reaches, because caches,
# results and copies are found by hash alone. So this is not `git gc` or `git repack`:
#
#  1. A pack is only added. It gets into the store when all in it has been read back and
#     compared with the list. No pack is ever changed or removed, because a reader may
#     have it open (design/loose-object-store.md: a live repack crashed readers).
#  2. A single file goes a run later at the earliest, when its object is in a pack. A
#     reader looks into the packs, then at the single file, and when it finds neither
#     looks for new packs. So it finds the object at every moment.
#
# It does not use `git prune-packed`: that also removes a folder that has become empty,
# which the server may be about to write into.
#
# A new object is a file again, also one that is in a pack: the server looks only for the
# file before it writes. The next run removes it.
set -euo pipefail

git=${1:?the git directory}
minutes=${PACK_AGE_MINUTES:-60} # younger files stay as they are: they are read most
least=${PACK_LEAST:-300000}      # fewer files are not worth a pack: a reader looks into each
objects=$git/objects
work=$git/../pack-work # on the same disk, so that a pack gets its place by a rename
export LC_ALL=C

say() { echo "caos-pack: $*"; }

exec 9> "$git/../pack.lock"
flock -n 9 || { say "another one is running" >&2; exit 1; }

# What a run that was killed left behind. Nobody else packs here.
rm -rf "$work"
mkdir "$work"
find "$objects/pack" -ignore_readdir_race -maxdepth 1 -name 'tmp_*' -mmin +60 -delete

ids_of() { # <idx file>, sorted as the index is
  git show-index < "$1" | cut -d' ' -f2
}

find "$objects" -ignore_readdir_race -mindepth 2 -maxdepth 2 -type f -size +0 -mmin "+$minutes" \
  -path "$objects/[0-9a-f][0-9a-f]/*" -printf '%P\n' | tr -d / |
  { grep -xE '[0-9a-f]{40}' || true; } | sort > "$work/old"
# One index after the other and nothing of them kept: together the packs have many times
# more objects than there are files.
for idx in "$objects"/pack/pack-*.idx; do
  if [ -e "$idx" ]; then ids_of "$idx" | comm -12 "$work/old" -; fi
done | sort -u > "$work/twice"

sed "s|^\(..\)|$objects/\1/|" "$work/twice" | tr '\n' '\0' | xargs -0 -r rm -f
say "$(wc -l < "$work/twice") files removed that are in a pack too"

comm -23 "$work/old" "$work/twice" > "$work/ids"
count=$(wc -l < "$work/ids")
if [ "$count" -lt "$least" ]; then
  say "$count old files: no new pack"
  rm -rf "$work"
  exit 0
fi

# Large files are compressed already, and comparing them costs the most. Short chains of
# differences: a read of the last one in a chain reads them all.
name=$(git --git-dir="$git" -c core.bigFileThreshold=1m -c pack.writeReverseIndex=true \
  pack-objects -q --threads=1 --window=10 --depth=8 --window-memory=256m \
  "$work/pack" < "$work/ids")
new=$work/pack-$name
# Reads every object and compares it with its hash.
git verify-pack "$new.idx"
ids_of "$new.idx" | sort | cmp - "$work/ids"
: > "$new.keep"
sync "$new".*
for part in keep pack rev idx; do # the index makes it visible, so that is the last
  mv "$new.$part" "$objects/pack/"
done
sync "$objects/pack"
say "$count files put into one pack of $(stat -c %s "$objects/pack/pack-$name.pack") bytes"
rm -rf "$work"
