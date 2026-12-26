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
#  2. A single file goes a run later at the earliest, when its object has been read out of
#     a pack in the same run. A reader looks into the packs, then at the single file, and when it finds neither
#     looks for new packs. So it finds the object at every moment.
#
# It does not use `git prune-packed`: that also removes a folder that has become empty,
# which the server may be about to write into.
#
# A new object is a file again, also one that is in a pack: the server looks only for the
# file before it writes. The next run removes it.
set -euo pipefail

git=$(cd "${1:?the git directory}" && pwd)
minutes=${PACK_AGE_MINUTES:-60} # younger files stay as they are: they are read most
least=${PACK_LEAST:-300000}      # fewer files are not worth a pack: a reader looks into each
most=${PACK_MOST:-500000}        # one pack: a run that is stopped loses all its reading
objects=$git/objects
# Where the pack is built: best on another disk. The server waits for each file it writes
# until the file system's journal is on the disk, and that waits for whatever else was
# written there, so also for a large pack.
build=${PACK_WORK:-$git/../pack-build}
work=$git/../pack-work # on the same disk, so that a pack gets its place by a rename
export LC_ALL=C

say() { echo "caos-pack: $*"; }

# Also held by offsite.sh while it copies the whole store, and by whoever checks the store
# by hand (`flock <stack>/pack.lock git fsck ...`): then this round is skipped.
exec 9>> "$git/../pack.lock"
flock -n 9 || { say "a check, a full copy or another run has the store: nothing done"; exit 0; }

# What a run that was killed left behind. Nobody else packs here.
rm -rf "$work" "$build"
mkdir "$work" "$build"
find "$objects/pack" -ignore_readdir_race -maxdepth 1 -name 'tmp_*' -mmin +60 -delete

# The end of a round that was not skipped, for the alarm: it also has to tell when a lock is
# never given back.
good() {
  rm -rf "$work" "$build"
  if [ -n "${PACK_METRIC:-}" ]; then
    timeout 60 aws cloudwatch put-metric-data --namespace "$PACK_METRIC" --metric-name PackingGood \
      --value 1 --unit Count || say "the metric could not be sent"
  fi
}

ids_of() { # <idx file>, sorted as the index is
  git show-index < "$1" | cut -d' ' -f2
}

# Puts <from>.<part> into the store as <name>.<part>, in the order given: the index makes
# a pack visible, so that is the last.
place() { # <from> <name> <part>...
  local from=$1 name=$2 part
  shift 2
  for part; do
    # Past the memory, so that nothing of it is left for the journal to wait for.
    dd if="$from.$part" of="$work/$name.$part" bs=4M oflag=direct conv=fsync status=none
    cmp "$from.$part" "$work/$name.$part"
  done
  if [ ! -e "$objects/pack/$name.keep" ]; then : > "$work/$name.keep"; fi
  chmod 444 "$work/$name".*
  sync "$work/$name".*
  for part in keep "$@"; do
    if [ -e "$work/$name.$part" ]; then mv "$work/$name.$part" "$objects/pack/"; fi
  done
  sync "$objects/pack"
}

# A run that was stopped while it put its pack into the store left one without an index,
# which an older stack/explode-packs cannot start with. It gets its index. It is never
# deleted, because nothing here can tell why the index is missing. Ours have an empty
# `.keep`; git writes a reason into its own.
for keep in "$objects"/pack/pack-*.keep; do
  half=${keep%.keep}
  if [ ! -e "$keep" ] || [ -s "$keep" ] || [ -e "$half.idx" ]; then continue; fi
  if [ ! -e "$half.pack" ]; then
    rm -f "$keep"
    continue
  fi
  (cd "$build" && GIT_CEILING_DIRECTORIES=$PWD git index-pack --threads=1 --rev-index -o half.idx "$half.pack") > /dev/null
  place "$build/half" "${half##*/}" rev idx
  say "${half##*/} has its index now"
done

find "$objects" -ignore_readdir_race -mindepth 2 -maxdepth 2 -type f -size +0 -mmin "+$minutes" \
  -path "$objects/[0-9a-f][0-9a-f]/*" -printf '%P\n' | tr -d / |
  { grep -xE '[0-9a-f]{40}' || true; } | sort > "$build/old"
# One index after the other and nothing of them kept: together the packs have many times
# more objects than there are files.
: > "$build/twice.all"
for idx in "$objects"/pack/pack-*.idx; do
  if [ ! -e "$idx" ]; then continue; fi
  ids_of "$idx" | comm -12 "$build/old" - > "$build/of-this"
  if [ ! -s "$build/of-this" ]; then continue; fi
  # Without a `.keep` stack/explode-packs may take the pack apart while this runs, and then
  # the files are all there is. Their objects go into a new pack below.
  half=${idx%.idx}
  if [ ! -e "$half.keep" ]; then continue; fi
  # Only what was read from this pack in this very run goes, because a pack that was whole
  # yesterday may be damaged today. `only` sees nothing but this pack, and git index-pack
  # works out each hash again. If anything is wrong the run ends here, with all files left.
  rm -rf "$build/only" "$build"/check.*
  git init -q --bare "$build/only"
  ln -s "$half.pack" "$half.idx" "$build/only/objects/pack/"
  git --git-dir="$build/only" pack-objects -q --stdout --threads=1 --window=0 \
    < "$build/of-this" > "$build/check.pack"
  (cd "$build" && GIT_CEILING_DIRECTORIES=$PWD git index-pack --threads=1 check.pack) > /dev/null
  ids_of "$build/check.idx" | cmp - "$build/of-this"
  rm -rf "$build/only" "$build"/check.*
  say "$(wc -l < "$build/of-this") objects read back from ${half##*/}"
  cat "$build/of-this" >> "$build/twice.all"
done
sort -u "$build/twice.all" > "$build/twice"

# In small portions, some 750 files a second, because this goes through the journal too:
# 2,000 at a time made the server's writes ten times slower.
sed "s|^\(..\)|$objects/\1/|" "$build/twice" | tr '\n' '\0' |
  xargs -0 -r -n 500 "$BASH" -c 'rm -f -- "$@" && sleep 0.5' rm
say "$(wc -l < "$build/twice") files removed that are in a pack too"

comm -23 "$build/old" "$build/twice" > "$build/new"
count=$(wc -l < "$build/new")
if [ "$count" -lt "$least" ]; then
  say "$count old files: no new pack"
  good
  exit 0
fi

# After a time without packing there are more than one run can read. The next takes the rest.
head -n "$most" "$build/new" > "$build/ids"
if [ "$count" -gt "$most" ]; then say "$((count - most)) old files are left for the next run"; fi
count=$(wc -l < "$build/ids")

# Large files are compressed already, and comparing them costs the most. Short chains of
# differences: a read of the last one in a chain reads them all.
git --git-dir="$git" -c core.bigFileThreshold=1m \
  pack-objects -q --stdout --threads=1 --window=10 --depth=8 --window-memory=256m \
  < "$build/ids" > "$build/new.pack"
# Takes every object out of the pack and works out its hash. It knows nothing of the
# store, so an object that only looks right there is not in this list.
name=$(cd "$build" && GIT_CEILING_DIRECTORIES=$PWD git index-pack --threads=1 --rev-index new.pack | cut -f2)
ids_of "$build/new.idx" | cmp - "$build/ids"
place "$build/new" "pack-$name" pack rev idx
say "$count files put into one pack of $(stat -c %s "$objects/pack/pack-$name.pack") bytes"
good
