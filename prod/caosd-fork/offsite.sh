#!/usr/bin/env bash
# Copies what is new in the server's git store to S3, a moment after it was written, and
# puts a store together again from those copies.
#
#   caos-offsite loop                      copy forever, one look every OFFSITE_SECONDS
#   caos-offsite once                      one look
#   caos-offsite restore <git dir> [until] into a new or an older store, as of the last
#                                          copy, or the last one not after `until`
#                                          (20261225T163000). With OFFSITE_HAVE, a time like
#                                          that, only what the store may lack since then:
#                                          a week has tens of thousands of copies.
#
# The store only gains objects: none is ever changed or dropped. pack.sh removes the
# file of an object only after a pack has it, and a copy takes new packs too. So a copy
# is a tar of the object files that are new since the last one, plus the whole list of
# refs, which is small. The refs are read BEFORE the objects are listed: whatever a ref
# names was stored before it, so it is in this copy or an earlier one. Every
# OFFSITE_FULL_HOURS a copy has all objects and starts a new chain.
#
# A pack is copied once, by its name and size, not each time its file has a new time: git
# touches the pack of every object that it is asked to store again, and a pack may be
# gigabytes. What a pack has under one name never changes.
#
# It only reads the store and never holds a lock in it. If a copy fails, the next one
# takes in what that one had.
#
# The copies have the names of private refs. So they are encrypted with a key that lies on
# the data disk: who reads the bucket reads nothing without that disk or a snapshot of it.
# No file name, log or metric has the name of a ref. The server's own keys, its secrets and
# the registry are not in the copies: a restore starts from a snapshot of the disk.
set -euo pipefail

target="${OFFSITE_TARGET:?s3://<bucket>/<prefix>, or a directory}" # without a slash at the end
state=${OFFSITE_STATE:-/var/lib/caos-offsite}
seconds=${OFFSITE_SECONDS:-10}
full_hours=${OFFSITE_FULL_HOURS:-168}
key=${OFFSITE_KEY:?the file made by age-keygen, which lies on the data disk}

put() { # <file> <name>
  case "$target" in
    s3://*) aws s3 cp --only-show-errors "$1" "$target/$2" ;;
    *) cp "$1" "$target/.$2" && mv "$target/.$2" "$target/$2" ;;
  esac
}
get_all() { # <folder> <names, one a line>: many small files, so not one by one
  local day days=() # with the hour
  case "$target" in
    s3://*)
      while read -r day; do days+=(--include "$day*"); done < <(cut -c1-11 <<< "$2" | sort -u)
      aws s3 cp --recursive --only-show-errors "$target/" "$1" --exclude '*' "${days[@]}"
      ;;
    *) while read -r day; do cp "$target/$day" "$1/"; done <<< "$2" ;;
  esac
}
names() { # every copy, oldest first
  case "$target" in
    s3://*) aws s3 ls "$target/" | awk '{ print $4 }' ;;
    *) ls "$target" ;;
  esac | grep -E '^[0-9]{8}T[0-9]{6}-(full|part)\.tar\.zst\.age$' | LC_ALL=C sort
}

once() {
  local git=${OFFSITE_GIT:?the git directory} work=$state/work now name kind=part due=no since=0 last=none
  now=$(date +%s)
  name=$(date -u -d "@$now" +%Y%m%dT%H%M%S)
  mkdir -p "$state"
  rm -rf "$work"
  mkdir "$work"
  if [ -e "$state/last" ]; then
    read -r last since < "$state/last"
  fi
  # A second full copy starts a chain that does not need the first. A new key has to: the
  # copies before it need the old one.
  age-keygen -y "$key" > "$work/recipient"
  if [ "$last" = none ] || ! cmp -s "$work/recipient" "$state/recipient"; then
    kind=full
    since=0
  elif [ $((now - $(cat "$state/full"))) -ge $((full_hours * 3600)) ]; then
    kind=full
    due=yes
    since=0
  fi
  if [ "$last" = "$name" ]; then return 0; fi
  # pack.sh removes files, which a full copy would miss while it reads. So only one of the
  # two at a time: if packing has the store, a full copy that is merely due waits for the
  # next look, and one that has to be waits for the lock.
  if [ "$kind" = full ] && [ -e "$git/../pack.lock" ]; then
    exec 8< "$git/../pack.lock"
    if ! flock -n 8; then
      if [ "$due" = yes ]; then
        kind=part
        read -r _ since < "$state/last"
      else
        flock 8
      fi
    fi
  fi

  # What git has to say names refs, so it stays out of the log.
  if ! git --git-dir="$git" for-each-ref --format='%(objectname) %(refname)' > "$work/refs" 2> "$work/git"; then
    echo "caos-offsite: the refs cannot be listed" >&2
    return 1
  fi
  cp "$git/HEAD" "$work/HEAD"
  # Names that begin with tmp_ are still being written. The clock of file times may run a
  # little behind, so this looks back further than the last copy, and leaves out what that
  # one saw.
  find "$git/objects" -ignore_readdir_race -name 'tmp_*' -prune -o -type f -newerct "@$((since > 60 ? since - 60 : 0))" \
    -printf 'objects/%P\0' | LC_ALL=C sort -z > "$work/seen"
  find "$git/objects/pack" -ignore_readdir_race -name 'tmp_*' -prune -o -type f \
    \( -name '*.pack' -o -name '*.idx' -o -name '*.rev' \) -printf 'objects/pack/%P\t%s\n' |
    LC_ALL=C sort > "$work/packs"
  if [ "$kind" = full ]; then
    cp "$work/seen" "$work/files"
    : > "$work/packs-had"
  else
    if [ -e "$state/packs" ]; then cp "$state/packs" "$work/packs-had"; else : > "$work/packs-had"; fi
    LC_ALL=C comm -12 "$work/packs" "$work/packs-had" | cut -f1 | tr '\n' '\0' | LC_ALL=C sort -z > "$work/packs-skip"
    LC_ALL=C comm -z -23 "$work/seen" "$state/seen" | LC_ALL=C comm -z -23 - "$work/packs-skip" > "$work/files"
  fi
  # Only what this copy takes counts as copied, not a pack that came after the list above.
  tr '\0' '\n' < "$work/files" | LC_ALL=C sort | LC_ALL=C join -t $'\t' - "$work/packs" |
    LC_ALL=C sort -u - "$work/packs-had" > "$work/packs-copied"
  if [ "$kind" = part ] && [ ! -s "$work/files" ] && cmp -s "$work/refs" "$state/refs"; then
    say_age 0
    return 0
  fi
  echo "$last" > "$work/after"
  # Only the sealed copy is ever a file: a full one may be as large as the store.
  tar -cf - -C "$work" refs HEAD after -C "$git" --null -T "$work/files" |
    zstd -q -3 | age --encrypt -i "$key" -o "$work/sealed"
  put "$work/sealed" "$name-$kind.tar.zst.age"
  mv "$work/refs" "$state/refs"
  mv "$work/packs-copied" "$state/packs"
  mv "$work/seen" "$state/seen"
  mv "$work/recipient" "$state/recipient"
  if [ "$kind" = full ]; then echo "$now" > "$state/full"; fi
  echo "$name $now" > "$state/last.new"
  mv "$state/last.new" "$state/last"
  echo "caos-offsite: $name-$kind, $(tr -cd '\0' < "$work/files" | wc -c) objects, $(stat -c %s "$work/sealed") bytes"
  say_age 0
}

# How old the last good look is, for the alarm.
say_age() { # <seconds>
  echo "$(($(date +%s) - $1))" > "$state/good"
  if [ -n "${OFFSITE_METRIC:-}" ] && [ $(($(date +%s) - $(cat "$state/told" 2>/dev/null || echo 0))) -ge 60 ]; then
    aws cloudwatch put-metric-data --namespace "$OFFSITE_METRIC" --metric-name OffsiteCopyGood \
      --value 1 --unit Count && date +%s > "$state/told"
  fi || true
}

loop() {
  while :; do
    # As a program of its own: in an `if`, `set -e` would not stop it at a failure.
    "$BASH" "$0" once || echo "caos-offsite: this copy failed, the next one makes up for it" >&2
    sleep "$seconds"
  done
}

restore() {
  local git=$1 until=${2:-99999999T999999} have=${OFFSITE_HAVE:-} work all chain name after before=none first=yes kept
  all=$(names | awk -v until="$until" 'substr($0, 1, 15) <= until')
  # From the last full copy on, or from the last one that the store must have already:
  # the next one then says whether it comes right after it.
  chain=$(awk -v have="$have" '
    have == "" ? /-full/ : substr($0, 1, 15) <= have { n = 0; found = 1 }
    { line[n++] = $0 }
    END { if (found) for (i = 0; i < n; i++) print line[i] }' <<< "$all")
  if [ -z "$chain" ]; then
    echo "caos-offsite: no copy to begin with there" >&2
    return 1
  fi
  if [ ! -e "$git" ]; then
    if [ -n "$have" ]; then echo "caos-offsite: there is no store with anything" >&2; return 1; fi
    git init -q --bare "$git"
  fi
  # A snapshot also has the permission to pack, and packing must not begin in the middle.
  exec 8>> "$git/../pack.lock"
  if ! flock -n 8; then
    echo "caos-offsite: waiting until packing is done"
    flock 8
  fi
  # A snapshot may be from a time when a pack was locked by hand.
  chattr -i "$git"/objects/pack/*.pack 2>/dev/null || true
  work=$(mktemp -d "$git/../offsite.XXXXXX")
  mkdir "$work/copies"
  get_all "$work/copies" "$chain"
  while read -r name; do
    mkdir "$work/new"
    age --decrypt -i "$key" "$work/copies/$name" | zstd -qdc | tar -C "$work/new" -xf - --no-same-owner
    # A copy that is missing in between would leave holes that show up much later.
    # One that reaches further back than it had to is fine.
    after=$(cat "$work/new/after")
    if [ "$first" = no ] && [[ "$name" != *-full.* && "$after" > "$before" ]]; then
      echo "caos-offsite: $name comes after $after, but $before was found" >&2
      return 1
    fi
    first=no
    before=${name:0:15}
    # Over what is there: a file that a crash left empty is replaced.
    if [ -d "$work/new/objects" ]; then cp -rf --preserve=mode "$work/new/objects/." "$git/objects/"; fi
    mv "$work/new/refs" "$work/refs"
    mv "$work/new/HEAD" "$work/HEAD"
    rm -rf "$work/new"
  done <<< "$chain"
  # The refs become exactly the list. Kept: what was there, beside the store.
  if [ -n "$(find "$git/refs" -type f -print -quit)" ] || [ -e "$git/packed-refs" ]; then
    kept=$(mktemp -d "$git/../refs-before-$(date -u +%Y%m%dT%H%M%S).XXXXXX")
    cp -a "$git/refs" "$kept/"
    if [ -e "$git/packed-refs" ]; then mv "$git/packed-refs" "$kept/"; fi
  fi
  find "$git/refs" -type f -delete
  LC_ALL=C sort -k2 "$work/refs" > "$git/packed-refs"
  cp "$work/HEAD" "$git/HEAD"
  rm -rf "$work"
  echo "caos-offsite: $git is as of $before, $(wc -l < "$git/packed-refs") refs. Looking for holes."
  # What git calls a badly formed object ("error in tree <hash>: duplicateEntries") was
  # stored like that: nothing is lost. Everything else it finds is.
  local found status=0
  found=$(LC_ALL=C git --git-dir="$git" fsck --full --no-dangling --no-progress 2>&1) || status=$?
  if [ -n "$found" ]; then echo "$found" >&2; fi
  if [ $((status & ~1)) -ne 0 ] || { [ "$status" -ne 0 ] &&
    grep -qvE '^((error|warning) in [a-z]+ [0-9a-f]+|warning|notice): ' <<< "$found"; }; then
    echo "caos-offsite: NOT complete, see above" >&2
    return 1
  fi
  echo "caos-offsite: complete"
}

case "${1:-}" in
  loop | once) "$1" ;;
  restore) restore "${2:?the git directory}" "${3:-}" ;;
  *) sed -n '2,/^set /p' "$0" | sed '$d' >&2; exit 2 ;;
esac
