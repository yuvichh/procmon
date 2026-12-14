#!/bin/sh
# Finds and removes the installer Procmon left on this computer's disk after
# the running system was installed from it, and gives the space to that
# system.
#
#   find     prints "<bytes> <disk> <locked|open> <grows|stays>", or nothing
#            when there is no installer. Needs no rights.
#   remove   deletes the installer's partitions and its boot entry, then
#            grows the system into the space when the system comes right
#            before it on the disk. Needs root. A locked disk's password is
#            read from standard input, after asking for it when that is a
#            terminal. Prints "<bytes removed> <bytes the system grew by>".
#
# Sizes and places are in 512-byte units, as the kernel reports them.
set -eu
LC_ALL=C
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export LC_ALL PATH

LOADER=43a9ef86-0d9d-4b96-9a83-8411b8128d02
MEDIA=e0493b60-3cff-4015-a6c9-1584523e3c09
MIB=2048
block=/sys/class/block

fail() {
    echo "$*" >&2
    exit 1
}
number() { cat "$block/$1/$2"; }
# The disk a partition is on.
disk_of() { basename "$(dirname "$(readlink -f "$block/$1")")"; }

# Procmon's partitions, by name.
ours=$(lsblk -rno NAME,PARTTYPE | while read -r name kind; do
    kind=$(printf %s "$kind" | tr 'A-F' 'a-f')
    if [ "$kind" = "$LOADER" ] || [ "$kind" = "$MEDIA" ]; then echo "$name"; fi
done)
if [ -z "$ours" ]; then
    [ "${1:-}" = find ] && exit 0
    fail "There is no installer on this computer's disks."
fi
disk=""
bytes=0
for name in $ours; do
    [ -f "$block/$name/partition" ] || fail "$name is not a partition."
    [ -z "$disk" ] && disk=$(disk_of "$name")
    [ "$(disk_of "$name")" = "$disk" ] || fail "The installer is spread over two disks."
    bytes=$((bytes + $(number "$name" size) * 512))
done

# The partition the running system is on, and the name it is unlocked
# under when it is encrypted.
source=$(findmnt -no SOURCE / | sed 's/\[.*$//')
kind=$(findmnt -no FSTYPE /)
part=$(basename "$(readlink -f "$source")")
mapping=""
if [ -d "$block/$part/dm" ]; then
    mapping=$(cat "$block/$part/dm/name")
    below=$(ls "$block/$part/slaves")
    case "$(cat "$block/$part/dm/uuid")" in
        CRYPT-LUKS*) part=$below ;;
        *) part="" ;;
    esac
fi

# Whether the system can take the space: it is a Btrfs file system on a
# partition of the same disk, and everything from its end to the installer's
# end is the installer or unused. It then grows to the next partition that
# is neither, or to the end of the disk, on a MiB boundary.
grows=stays
start=0
end=0
last=$(($(number "$disk" size) - 34))
if [ "${1:-}" = remove ] && [ "$(id -u)" = 0 ]; then
    # The table says exactly; the guess above is for looking without rights.
    unit=$(($(cat "$block/$disk/queue/logical_block_size") / 512))
    stated=$(sfdisk -d "/dev/$disk" 2>/dev/null | sed -n 's/^last-lba: *//p')
    [ -n "$stated" ] && last=$(((stated + 1) * unit))
fi
if [ "$kind" = btrfs ] && [ -n "$part" ] && [ "$(echo "$part" | wc -w)" = 1 ] &&
    [ -f "$block/$part/partition" ] && [ "$(disk_of "$part")" = "$disk" ]; then
    start=$(number "$part" start)
    end=$((start + $(number "$part" size)))
    limit=$last
    for other in "$block/$disk"/*/partition; do
        name=$(basename "$(dirname "$other")")
        case " $(echo $ours) " in *" $name "*) continue ;; esac
        at=$(number "$name" start)
        if [ "$at" -ge "$end" ] && [ "$at" -lt "$limit" ]; then limit=$at; fi
    done
    limit=$((limit / MIB * MIB))
    grows=grows
    for name in $ours; do
        at=$(number "$name" start)
        if [ "$at" -lt "$end" ] || [ $((at + $(number "$name" size))) -gt "$limit" ]; then grows=stays; fi
    done
    [ "$limit" -gt "$end" ] || grows=stays
fi

if [ "${1:-}" = find ]; then
    locked=open
    [ -n "$mapping" ] && [ "$grows" = grows ] && locked=locked
    echo "$bytes $disk $locked $grows"
    exit 0
fi
[ "${1:-}" = remove ] || fail "Say find or remove."
[ "$(id -u)" = 0 ] || fail "Removing the installer needs administrator rights."

for name in $ours; do
    if findmnt -n -S "/dev/$name" > /dev/null 2>&1; then
        fail "/dev/$name is in use. Unmount it, then try again."
    fi
done

# The password is checked before anything changes, so that a wrong one
# cannot leave the job half done.
password=""
if [ "$grows" = grows ] && [ -n "$mapping" ]; then
    if [ -t 0 ]; then
        printf 'Password this disk is unlocked with: ' >&2
        stty -echo 2> /dev/null || true
        IFS= read -r password || true
        stty echo 2> /dev/null || true
        echo >&2
    else
        IFS= read -r password || true
    fi
    printf '%s\n' "$password" | cryptsetup open --test-passphrase "/dev/$part" > /dev/null 2>&1 ||
        fail "That is not this disk's password. Nothing was changed."
fi

numbers=""
for name in $ours; do numbers="$numbers $(number "$name" partition)"; done
# The disk is in use, so the kernel is told about each change by itself
# rather than asked to read the whole table again.
sfdisk --force --no-reread --delete "/dev/$disk" $numbers > /dev/null 2>&1 || true
for each in $numbers; do
    partx -d --nr "$each" "/dev/$disk" 2> /dev/null || true
done
left=$(sfdisk -d "/dev/$disk" | tr 'A-F' 'a-f' | grep -c -e "type=$LOADER" -e "type=$MEDIA" || true)
[ "$left" = 0 ] || fail "The installer's partitions could not be deleted."
for name in $ours; do
    [ ! -e "$block/$name" ] || fail "The installer is deleted, but this system still sees it. Restart to finish."
done

if command -v efibootmgr > /dev/null 2>&1; then
    for entry in $(efibootmgr 2> /dev/null | sed -n 's/^Boot\([0-9A-Fa-f]\{4\}\)[* ] *Procmon installer.*/\1/p'); do
        efibootmgr -q -b "$entry" -B 2> /dev/null || true
    done
fi

grown=0
if [ "$grows" = grows ]; then
    unit=$(($(cat "$block/$disk/queue/logical_block_size") / 512))
    echo ", $(((limit - start) / unit))" |
        sfdisk --force --no-reread -N "$(number "$part" partition)" "/dev/$disk" > /dev/null 2>&1 || true
    partx -u --nr "$(number "$part" partition)" "/dev/$disk" 2> /dev/null || true
    [ "$(number "$part" size)" = $((limit - start)) ] ||
        fail "The installer is deleted, but the system's partition could not be grown. The space is unallocated."
    if [ -n "$mapping" ]; then
        printf '%s\n' "$password" | cryptsetup resize "$mapping" > /dev/null 2>&1 ||
            fail "The installer is deleted and the system's partition has grown. Unlocking it to grow the file system failed: restart, then run: btrfs filesystem resize max /"
    fi
    btrfs filesystem resize max / > /dev/null ||
        fail "The installer is deleted and the system's partition has grown, but its file system did not: run: btrfs filesystem resize max /"
    grown=$(((limit - end) * 512))
fi
echo "$bytes $grown"
