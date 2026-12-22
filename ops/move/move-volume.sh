#!/usr/bin/env bash
# SPDX-License-Identifier: FSL-1.1-ALv2
# Copies one Docker volume into an empty or absent one, with owners, modes, times, links and extended
# attributes, and compares the two (docs/data-move.md). The way back is the same command with a
# new volume name as the target.
#
#   move-volume.sh plan   --from VOLUME [--to VOLUME]
#   move-volume.sh copy   --from VOLUME --to VOLUME [--workload ID --uid UID] [--write]
#                         [--wipe-partial] [--dir DIR]
#   move-volume.sh verify --from VOLUME --to VOLUME [--dir DIR]
#
# --workload and --uid are for a target the engine has not created yet: the engine only mounts a
# volume that carries both as labels.
# Everything that uses either volume must be stopped. Without --write nothing is written.
# `a && b || die`: b is a test here, never a command. Scripts for the containers are single-quoted.
# shellcheck disable=SC2015,SC2016
set -euo pipefail
# shellcheck source=ops/move/lib.sh
. "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib.sh"

# Any local Debian image with GNU cp and perl; the engine's own Postgres runs on this one.
image=${MOVE_HELPER_IMAGE:-postgres:18-trixie}
helper=$label-move-$$

# in_helper <rw or ro> <script>: root without network, low priority, the source read-only.
in_helper() {
  local target=() mode=$1
  [ -z "$to" ] || ! exists "$to" || target=(--mount "type=volume,src=$to,dst=/to$([ "$mode" = rw ] || echo ,readonly),volume-nocopy")
  docker run --rm -i --name "$helper" --pull never --network none --user 0:0 --entrypoint bash \
    --cpu-shares 128 --memory 1g --read-only --tmpfs /tmp --security-opt no-new-privileges \
    --cap-drop ALL --cap-add CHOWN --cap-add DAC_OVERRIDE --cap-add FOWNER --cap-add FSETID --cap-add MKNOD --cap-add SETFCAP \
    --mount "type=volume,src=$from,dst=/from,readonly,volume-nocopy" ${target[@]+"${target[@]}"} \
    "$image" -euo pipefail -c "$2"
}

exists() { docker volume inspect "$1" >/dev/null 2>&1; }

check_volume() {
  matches "$1" "$volume_name" || die "not a volume name: $1"
  [ "$1" = "$from" ] || return 0
  exists "$1" || die "volume $1 does not exist"
}

unused() {
  local users
  users=$(docker ps --filter "volume=$1" --format '{{.Names}}')
  [ -z "$users" ] || die "volume $1 is in use by a running container, stop it first: $users"
}

# An answer in words: a helper that did not run must not look like an empty volume.
is_empty() {
  local state
  state=$(in_helper ro 'if [ -z "$(find /to -mindepth 1 -printf x -quit)" ]; then echo empty; else echo full; fi') || die "could not read $to"
  [ "$state" = empty ]
}

# One line per entry: path, type, mode, owner, size, modification time, link target, attributes and
# sha256. Bytes outside printable ASCII appear as \xNN, so a name cannot break a line or a terminal.
manifest='
cat >/tmp/manifest.pl <<"PERL"
use strict; use Digest::SHA; use File::Find;
require "syscall.ph";
sub safe { my $s = shift; $s =~ s/([^!-\[\]-~])/sprintf("\\x%02x", ord $1)/ge; $s }
sub attribute { my ($path, $name) = @_; my $value = "\0" x 65536;
  my $n = syscall(&SYS_lgetxattr, $path, $name, $value, 65536); die "$path: $!" if $n < 0; substr($value, 0, $n) }
my ($root, %first) = @ARGV; my ($files, $bytes) = (0, 0);
chdir $root or die $!;
find({ no_chdir => 1, preprocess => sub { sort @_ }, wanted => sub {
  my $path = $_; my @s = lstat $path or die "$path: $!"; my $type = $s[2] >> 12;
  my $list = "\0" x 65536; my $n = syscall(&SYS_llistxattr, $path, $list, 65536); die "$path: $!" if $n < 0;
  my $attributes = join ",", map { safe($_) . "=" . unpack("H*", attribute($path, $_)) } sort split /\0/, substr($list, 0, $n);
  my $content = "-";
  if ($type == 10) { $content = "to " . safe(readlink $path) }
  elsif ($type == 8) { $files++; $bytes += $s[7];
    my $inode = "$s[0]:$s[1]";
    if ($s[3] > 1 && $first{$inode}) { $content = "same file as " . $first{$inode} }
    else { $first{$inode} = safe($path); $content = Digest::SHA->new(256)->addfile($path, "b")->hexdigest } }
  elsif ($type == 2 || $type == 6) { $content = "device $s[6]" }
  printf "%s type=%o mode=%04o owner=%d:%d size=%s time=%d %s [%s]\n",
    safe($path), $type, $s[2] & 07777, $s[4], $s[5], ($type == 4 ? "-" : $s[7]), $s[9], $content, $attributes;
} }, ".");
print STDERR "$files files, $bytes bytes\n";
PERL
'

plan() {
  check_volume "$from"
  say "source: $from"
  say "containers: $(docker ps -a --filter "volume=$from" --format '{{.Names}} ({{.State}})' | tr '\n' ' ')"
  in_helper ro 'cd /from
    echo "files: $(find . -type f -printf x | wc -c), directories: $(find . -type d -printf x | wc -c), symlinks: $(find . -type l -printf x | wc -c), other: $(find . ! -type f ! -type d ! -type l -printf x | wc -c)"
    echo "size: $(du -sm . | cut -f1) MB on disk, $(du -sm --apparent-size . | cut -f1) MB of content"
    echo "owners (uid:gid, entries):"; find . -printf "  %U:%G\n" | sort | uniq -c
    echo "free: $(df -Pm . | awk "NR == 2 { print \$4 }") MB"'
  [ -n "$to" ] || return 0
  check_volume "$to"
  if ! exists "$to"; then say "target: $to does not exist"; elif is_empty; then say "target: $to is empty"; else say "target: $to is NOT empty"; fi
}

copy() {
  local identity='' needed free
  check_volume "$from"
  check_volume "$to"
  [ "$from" != "$to" ] || die "source and target are the same volume"
  open_dir volume
  unused "$from"
  unused "$to"
  if exists "$to"; then
    identity=$(volume_identity "$to")
    if already_verified "$identity"; then return 0; fi
    if ! is_empty; then
      [ "$wipe_partial" = 1 ] || die "the target is not empty. If an earlier run was cut off, repeat with --wipe-partial"
      was_started "$identity" || die "the target is not empty, and not by an unfinished run of this script: nothing is wiped"
    fi
  elif matches "$to" "$engine_volume"; then
    matches "$uid" '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$' && matches "$workload" '^[a-z0-9][a-z0-9-]{0,62}$' \
      || die "the engine has not created $to yet: give --workload and --uid (engine.workloads.uid)"
    matches "$to" "engine_${workload}_" || die "$to is not a volume of workload $workload"
  fi
  needed=$(in_helper ro 'du -sk /from | cut -f1')
  free=$(in_helper ro 'df -Pk /from | awk "NR == 2 { print \$4 }"')
  need_space "Docker's data directory" "$free" "$needed"
  if dry_run; then return 0; fi
  if [ -z "$identity" ]; then
    if [ -n "$uid" ]; then
      docker volume create --label "$label.managed=true" --label "$label.workload=$workload" --label "$label.uid=$uid" "$to" >/dev/null
    else
      docker volume create "$to" >/dev/null
    fi
    identity=$(volume_identity "$to")
  fi
  mark_started "$identity"
  # Naming xattr again makes cp fail, not shrug, when an attribute cannot be copied.
  in_helper rw 'find /to -mindepth 1 -delete; cp -a --preserve=xattr --reflink=auto /from/. /to/; sync -f /to'
  unused "$from"
  compare || die "the copy is not identical to the source: do not use it"
  mark_verified "$identity"
  say "done: $from is copied to $to and verified"
}

compare() {
  local result
  result=$(in_helper ro "$manifest"'
    perl /tmp/manifest.pl /from >/tmp/a 2>/tmp/a.sum & reader=$!
    perl /tmp/manifest.pl /to >/tmp/b 2>/tmp/b.sum || { cat /tmp/b.sum; echo unreadable; exit 0; }
    wait $reader || { cat /tmp/a.sum; echo unreadable; exit 0; }
    if cmp -s /tmp/a /tmp/b; then cat /tmp/a.sum; echo identical; exit 0; fi
    echo "source: $(cat /tmp/a.sum)"; echo "target: $(cat /tmp/b.sum)"
    { diff /tmp/a /tmp/b || true; } | { grep "^[<>]" || true; } | awk "NR <= 40"
    echo different') || die "the comparison did not finish"
  say "$result"
  [ "$(tail -n 1 <<<"$result")" = identical ]
}

verify() {
  check_volume "$from"
  check_volume "$to"
  exists "$to" || die "volume $to does not exist"
  open_dir volume
  unused "$from"
  unused "$to"
  if compare; then mark_verified "$(volume_identity "$to")"; return 0; fi
  rm -f "$marker.verified"
  exit 1
}

cleanup() {
  docker rm -f "$helper" >/dev/null 2>&1 || true
  rm -rf -- "$work"
}

parse "$@"
workspace
case $verb in
  plan | copy | verify) "$verb" ;;
  *) die "usage: move-volume.sh plan|copy|verify --from VOLUME [--to VOLUME] (see the head of this file)" ;;
esac
