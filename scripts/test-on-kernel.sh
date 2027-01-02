#!/bin/sh
# Runs the tests in a VM with another version of Linux, so TiVisor uses the KVM of that version.
#
#   scripts/test-on-kernel.sh 6.12                    what `cargo test` runs, without doc tests
#   scripts/test-on-kernel.sh 6.18 interrupts clock   long tests, named as for long-tests.sh
#
# The VM has a small file system, so the test of a disk on a full one runs here, also without root:
# TEST_NAME=linux_does_not_notice_that_the_host_had_no_space
#
# The host needs nested virtualization, scripts/fetch-test-kernel.sh, QEMU, busybox-static,
# curl, dpkg-deb, xz, modinfo, mke2fs, and memory for the VM. Nothing on the host is changed,
# and the VM has no network but its loopback. The KVM of the host is still below that of the VM, so
# the results are not those of a real host with that version, and time limits can fail more often.
#
# The exit code is 0 only if every test of the plan has reported its end and none failed. The
# logs stay in .tmp/kernel-tests/. Settings in the environment:
#   QEMU             the program, by default qemu-system-x86_64
#   TEST_CPUS        CPUs of the VM, by default 32
#   TEST_MEMORY_GIB  memory of the VM, by default 32
#   TEST_DIRECTORY   for the disk of the VM and other temporary files, by default .tmp/. All tests need
#                    up to 6 GB there. Not /dev/shm, which would take the memory of the host
#   TEST_LIMIT       seconds for each file of tests, by default 3600
#   TEST_NAME        run only the test with this full name
#   TEST_AS_ROOT     run the tests as root in the VM, for those that say NOT TESTED otherwise:
#                    TEST_AS_ROOT=1 TEST_NAME=start::one_more_user_can_connect
#                    or TEST_NAME=root::linux_runs_with_a_disk_and_a_network
#                    or TEST_NAME=tests::power_loss::stored_variables_survive_a_loss_of_power
#   KVM_OPTIONS      parameters for the module kvm_intel in the VM, such as preemption_timer=0
#   SHMEM_ENABLED    the setting of that name in /sys/kernel/mm/transparent_hugepage in the VM, for
#                    example advise, which lets guest RAM have 2 MiB pages when it is first used
#   HUGE_PAGES_2M, HUGE_PAGES_1G
#                    how many pages of 2 MiB and of 1 GiB the VM reserves. Some tests need them, and
#                    say NOT TESTED otherwise: HUGE_PAGES_2M=1024 HUGE_PAGES_1G=4 TEST_AS_ROOT=1
#   TIVISOR_MEASURE  also run the long tests that only measure, see tests/common/measure.rs
set -eu

fail() {
    echo "error: $*" >&2
    exit 1
}

# Official packages. The checksums belong to packages whose signed lists were verified. Debian
# keeps old packages, Alpine does not: if that one has gone, choose a newer one here.
debian=https://snapshot.debian.org/archive
case ${1-} in
6.12) # built in December 2026
    release=6.12.122+deb13-amd64
    package=linux-image-${release}_6.12.122-1_amd64.deb
    url=$debian/debian-security/20261216T150903Z/pool/updates/main/l/linux-signed-amd64
    checksum=0a8bcdd2e6177a15a3226a1e0e51b9b2d1d7b8f7a4c803fbcf934534f94350f1
    ;;
6.18) # built in December 2026
    release=6.18.71-0-lts
    package=linux-lts-6.18.71-r0.apk
    url=https://dl-cdn.alpinelinux.org/alpine/v3.24/main/x86_64
    checksum=15f51f510da4f57268cdbe761470ec461530ce1cd8ee21fd77049bc1b1f9de06
    ;;
6.18.15) # built in February 2026
    release=6.18.15+deb14-amd64
    package=linux-image-${release}_6.18.15-1_amd64.deb
    url=$debian/debian/20260228T145310Z/pool/main/l/linux-signed-amd64
    checksum=4814933c4fa301195c755ab5a365fc30e352472fdd5ffb664aad223ffc1c14fe
    ;;
*)
    echo "usage: $0 6.12|6.18|6.18.15 [long test...]" >&2
    exit 2
    ;;
esac
version=$1
shift

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
export CARGO_TARGET_DIR="$root/target"
qemu=${QEMU:-qemu-system-x86_64}
limit=${TEST_LIMIT:-3600}
case ${HUGE_PAGES_2M:+a}${HUGE_PAGES_1G:+b} in
"") huge_pages= ;;
ab) huge_pages="export TIVISOR_HUGE_PAGES=1" ;;
*) fail "the tests need both HUGE_PAGES_2M and HUGE_PAGES_1G" ;;
esac
user=$(id -u)
group=$(id -g)
[ -z "${TEST_AS_ROOT-}" ] || {
    user=0
    group=0
}
PATH=$PATH:/usr/sbin:/sbin
for tool in "$qemu" busybox curl dpkg-deb xz modinfo mke2fs setpriv; do
    command -v "$tool" >/dev/null || fail "there is no $tool"
done
[ -f .tmp/test-kernel/vmlinuz ] || fail "run scripts/fetch-test-kernel.sh first"

logs=$root/.tmp/kernel-tests/$version-$(date +%Y%m%d-%H%M%S)-$$
mkdir -p "$logs"
work=$(mktemp -d "${TEST_DIRECTORY:-$root/.tmp}/test-on-kernel.XXXXXX")
vm=
clean() {
    [ -z "$vm" ] || kill "$vm" 2>/dev/null || true
    rm -rf "$work"
}
trap clean EXIT
# `timeout` sends its signal twice. The second one must not end this before everything is removed.
trap 'trap "" HUP INT TERM; exit 129' HUP
trap 'trap "" HUP INT TERM; exit 130' INT
trap 'trap "" HUP INT TERM; exit 143' TERM

# The kernel. The package is only unpacked, none of its scripts run.
store=$root/.tmp/host-kernels
mkdir -p "$store" "$work/package"
matches() {
    echo "$checksum  $1" | sha256sum --check --status 2>/dev/null
}
if ! matches "$store/$package"; then
    url=$url/$(echo "$package" | sed 's/+/%2B/g')
    curl --fail --silent --show-error --location --output "$work/package.deb" "$url"
    matches "$work/package.deb" || fail "wrong checksum of $url"
    mv "$work/package.deb" "$store/$package"
fi
case $package in
*.deb)
    dpkg-deb --extract "$store/$package" "$work/package"
    modules=$work/package/usr/lib/modules/$release
    kernel=$work/package/boot/vmlinuz-$release
    ;;
*.apk)
    tar --warning=no-unknown-keyword -xzf "$store/$package" -C "$work/package"
    modules=$work/package/lib/modules/$release
    kernel=$work/package/boot/vmlinuz-lts
    ;;
esac

# The programs of the tests, and how many tests each of them has.
if [ $# -eq 0 ]; then
    profile=debug
    test_arguments=--show-output
    list_arguments=
    cargo test --no-run -p tivisor -p tivisor-common -p tivisor-launch \
        -p tivisor-variables 2>"$logs/build.log" || {
        cat "$logs/build.log" >&2
        fail "the build failed"
    }
else
    # The same as in long-tests.sh. The VM has no C compiler for the test of scripts/uapi-tests.sh.
    profile=release
    test_arguments="--ignored --nocapture --test-threads=1 --skip uapi_headers"
    list_arguments="--ignored --skip uapi_headers"
    targets=
    variables=
    for step in "$@"; do
        case $step in
        lib) targets="$targets --lib --bins" ;;
        variables) variables=1 ;;
        *) targets="$targets --test $step" ;;
        esac
    done
    build() {
        command=$1
        shift
        cargo "$command" --release --config profile.release.debug-assertions=true \
            --config profile.release.overflow-checks=true -p "$@"
    }
    # The step `lib` alone does not build the program, which the VM needs for `tivisor check`.
    # shellcheck disable=SC2086 # several arguments
    {
        build build tivisor &&
            { [ -z "$targets" ] || build test tivisor --no-run $targets; } &&
            { [ -z "$variables" ] || {
                build test tivisor-variables --no-run --lib &&
                    build test tivisor-common --no-run --test variables
            }; }
    } 2>"$logs/build.log" || {
        cat "$logs/build.log" >&2
        fail "the build failed"
    }
fi
if [ -n "${TEST_NAME-}" ]; then
    test_arguments="$test_arguments --exact $TEST_NAME"
    list_arguments="$list_arguments --exact $TEST_NAME"
fi

image=$work/root
mkdir -p "$image"/bin "$image"/sbin "$image"/usr/bin "$image"/dev "$image"/proc "$image"/sys \
    "$image"/etc "$image"/tmp "$image"/tests "$image"/small \
    "$image$root/crates/tivisor" "$image$root/crates/tivisor-launch" \
    "$image$root/crates/tivisor-variables" \
    "$image$root/target/tmp" "$image$root/.tmp"
chmod 1777 "$image/tmp"
chmod 755 "$image/bin"

# Copies a program or library to the same path in the image, with the libraries it needs.
add() {
    mkdir -p "$image$(dirname "$1")"
    cp -L "$1" "$image$1"
    # A program without libraries makes ldd fail.
    { ldd "$1" 2>/dev/null || true; } | grep -o '/[^ ]*' | while read -r library; do
        [ -e "$image$library" ] || {
            mkdir -p "$image$(dirname "$library")"
            cp -L "$library" "$image$library"
        }
    done
}

sed -n 's/^ *Executable \(unittests \)\{0,1\}\([^ ]*\) (\(.*\))$/\2 \3/p' "$logs/build.log" \
    >"$work/programs"
: >"$logs/plan"
planned=0
while read -r source program; do
    case $program in
    /*) ;;
    *) program=$root/$program ;;
    esac
    name=$(basename "$source" .rs)
    # Each crate has a file src/lib.rs.
    case $(basename "$program") in
    tivisor_common-*) name=common-$name ;;
    tivisor_variables-*) name=variables-$name ;;
    tivisor_launch-*) name=launch-$name ;;
    esac
    # shellcheck disable=SC2086 # several arguments
    (cd crates/tivisor && "$program" --list $list_arguments) >"$work/list" ||
        fail "cannot list the tests of $source"
    sed -n 's/: test$//p' "$work/list" >"$logs/$name.list"
    count=$(wc -l <"$logs/$name.list")
    planned=$((planned + count))
    [ "$count" -gt 0 ] || continue
    add "$program"
    echo "$name $count $program $test_arguments" >>"$logs/plan"
done <"$work/programs"
[ "$planned" -gt 0 ] || fail "there are no tests to run"

add "$root/target/$profile/tivisor"
# Only the tests of their own crates have built them.
for program in tivisor-launch tivisor-variables; do
    [ ! -f "$root/target/$profile/$program" ] || add "$root/target/$profile/$program"
done
cp -r .tmp/test-kernel "$image$root/.tmp/"
# Tests compare the code with the documents, and run the scripts for systemd and Ubuntu.
cp -r docs examples "$image$root/"
mkdir "$image$root/scripts"
cp scripts/try-ubuntu.sh "$image$root/scripts/"
# One compares the source with its own lists.
cp -r crates/tivisor/src "$image$root/crates/tivisor/"
# The formats of the saved data, and saved data of the releases. One test looks for the announcements
# of the changes.
cp CHANGELOG.md "$image$root/"
mkdir "$image$root/crates/tivisor/tests"
cp -r crates/tivisor/tests/saved_formats "$image$root/crates/tivisor/tests/"
# From scripts/build-firmware.sh. Without it, the tests that need it fail and say so.
[ ! -f .tmp/firmware/OVMF.fd ] || {
    mkdir "$image$root/.tmp/firmware"
    for file in OVMF.fd OVMF.fd.info OVMF-variables.fd OVMF-variables.fd.info; do
        [ ! -f ".tmp/firmware/$file" ] || cp ".tmp/firmware/$file" "$image$root/.tmp/firmware/"
    done
}
# The first ones after `setpriv` are for the script that builds the firmware, and the last lines for
# those for systemd and Ubuntu.
for program in sh awk cp mktemp sleep stty true timeout mke2fs setpriv \
    bash cut dirname env head nproc tail truncate wc \
    cat chmod chown cmp date flock grep id install ln ls mkdir mv readlink rm rmdir sed \
    basename setsid sha256sum stat sync tee touch tr; do
    # Not `command -v`, because some of them are also part of the shell. Those of the system come first,
    # because a script with the same name elsewhere could need what the VM does not have.
    path=$(PATH=/usr/bin:/bin:/usr/sbin:/sbin:$PATH busybox which "$program") || fail "there is no $program"
    add "$path"
    # Tests use these in /bin.
    [ -e "$image/bin/$program" ] || cp "$image$path" "$image/bin/$program"
done
cp "$(command -v busybox)" "$image/bin/busybox"
[ ! -f /etc/mke2fs.conf ] || cp /etc/mke2fs.conf "$image/etc/"
# Ownership records identify the host with this. The ID of the real host stays there.
od -An -N16 -tx1 /dev/urandom | tr -d ' \n' >"$image/etc/machine-id"
echo >>"$image/etc/machine-id"
cp "$logs/plan" "$image/tests/plan"

# Lines with this word come from the script in the VM, not from a test.
mark=@@$(od -An -N8 -tx1 /dev/urandom | tr -d ' \n')
cat >"$image/tests/run" <<EOF
mark=$mark
limit=$limit
user="$user"
group="$group"
directory="$root/crates/tivisor"
${TIVISOR_MEASURE:+export TIVISOR_MEASURE=1}
$huge_pages
tivisor="$root/target/$profile/tivisor"
EOF
cat >>"$image/tests/run" <<'EOF'
export PATH=/bin:/sbin:/usr/bin:/usr/sbin
b=/bin/busybox
as_user() {
    setpriv --reuid "$user" --regid "$group" --clear-groups "$@"
}
$b stty -F /dev/ttyS1 raw 115200
# Tests that mount file systems only do it if this is set.
export TIVISOR_TEST_VM=1
# For the tests that need a full disk. A failure is a failure of those tests.
export TIVISOR_SMALL_DIRECTORY=/small
# The files belong to whoever has built the image. Programs that start as root look at these.
[ "$user" != 0 ] || $b chown 0:0 / /tmp /bin /bin/*
$b mount -t tmpfs -o "size=8m,mode=700,uid=$user,gid=$group" small /small ||
    export TIVISOR_SMALL_DIRECTORY=/small/is/missing
{
    echo "$mark kernel $($b uname -r)"
    echo "$mark settings clocksource=$($b cat /sys/devices/system/clocksource/clocksource0/current_clocksource)"
    echo "$mark settings shmem_enabled=$($b sed 's/.*\[\(.*\)\].*/\1/' /sys/kernel/mm/transparent_hugepage/shmem_enabled)"
    # With another setting, KVM may use different code than on a real host.
    for name in enable_apicv ept enable_shadow_vmcs preemption_timer unrestricted_guest; do
        echo "$mark settings kvm_intel.$name=$($b cat /sys/module/kvm_intel/parameters/$name)"
    done
    cd "$directory"
    if as_user "$tivisor" check; then
        while read -r name count program arguments; do
            echo "$mark begin $name"
            start=$($b date +%s)
            code=0
            as_user timeout --kill-after=10 "$limit" "$program" $arguments </dev/null || code=$?
            echo
            echo "$mark end $name $code $(($($b date +%s) - start))"
        done </tests/plan
        echo "$mark done"
    fi
} 2>&1 | $b cat >/dev/ttyS1
$b sync
$b poweroff -f
EOF

# What starts in the VM: it loads the drivers and changes to the image with the tests.
initramfs=$work/initramfs
mkdir -p "$initramfs/modules" "$initramfs/root" "$initramfs/proc" "$initramfs/sys" "$initramfs/dev"
cp "$(command -v busybox)" "$initramfs/busybox"
: >"$work/loaded"
module_file() {
    dashes=$(echo "$1" | tr _ -)
    find "$modules/kernel" -name "$1.ko.*" -o -name "$dashes.ko.*" | head -n 1
}
# Unpacks a module after those that it needs, unless the kernel contains it.
load() {
    file=$(module_file "$1")
    [ -n "$file" ] || {
        grep -q "/\($1\|$(echo "$1" | tr _ -)\)\.ko\$" "$modules/modules.builtin" ||
            fail "the package has no module $1"
        return 0
    }
    ! grep -qx "$1" "$work/loaded" || return 0
    case $file in
    *.gz) gzip -dc "$file" ;;
    *) xz -dc "$file" ;;
    esac >"$initramfs/modules/$1.ko"
    for needed in $(modinfo -F depends "$initramfs/modules/$1.ko" | tr , ' '); do
        load "$needed"
    done
    echo "$1" >>"$work/loaded"
}
# ext4 asks for this one by its name, if the kernel does not contain it.
[ -z "$(module_file crc32c_generic)" ] || load crc32c_generic
for module in virtio_pci virtio_blk ext4 kvm-intel nbd loop tun; do
    load "$module"
done
case ${KVM_OPTIONS-} in
*[!A-Za-z0-9_=\ -]*)
    echo "error: KVM_OPTIONS has a character that no parameter needs" >&2
    exit 2
    ;;
esac
sed "s/^kvm-intel\$/& ${KVM_OPTIONS-}/" "$work/loaded" >"$initramfs/modules/order"
[ -z "${SHMEM_ENABLED-}" ] || echo "$SHMEM_ENABLED" >"$initramfs/modules/shmem_enabled"
[ -z "${HUGE_PAGES_2M-}" ] || echo "$HUGE_PAGES_2M" >"$initramfs/modules/huge_pages_2048"
[ -z "${HUGE_PAGES_1G-}" ] || echo "$HUGE_PAGES_1G" >"$initramfs/modules/huge_pages_1048576"
cat >"$initramfs/init" <<'EOF'
#!/busybox sh
b=/busybox
stop() {
    $b echo "the VM of the tests cannot start: $*"
    $b poweroff -f
}
$b mount -t proc proc /proc
$b mount -t sysfs sys /sys
$b mount -t devtmpfs dev /dev
while read -r module options; do
    # shellcheck disable=SC2086 # several options
    $b insmod "/modules/$module.ko" $options || stop "module $module"
    # The kernel only warns about a parameter that it does not know.
    for option in $options; do
        [ -e "/sys/module/$($b echo "$module" | $b tr - _)/parameters/${option%%=*}" ] ||
            stop "$module has no parameter ${option%%=*}"
    done
done </modules/order
# The usual settings of Ubuntu, where the tests run otherwise.
$b echo madvise >/sys/kernel/mm/transparent_hugepage/enabled
[ ! -e /modules/shmem_enabled ] ||
    $b cat /modules/shmem_enabled >/sys/kernel/mm/transparent_hugepage/shmem_enabled ||
    stop "SHMEM_ENABLED"
# The kernel reserves fewer if it does not find the memory, and tells no error.
for size in 2048 1048576; do
    [ -e "/modules/huge_pages_$size" ] || continue
    count=/sys/kernel/mm/hugepages/hugepages-${size}kB/nr_hugepages
    $b cat "/modules/huge_pages_$size" >"$count"
    $b cmp "/modules/huge_pages_$size" "$count" || stop "no huge pages of $size KiB"
done
$b mount -t ext4 /dev/vda /root || stop "disk"
$b ln -s /proc/self/fd /dev/fd
$b ln -s /proc/self/fd/0 /dev/stdin
$b ln -s /proc/self/fd/1 /dev/stdout
$b ln -s /proc/self/fd/2 /dev/stderr
$b mkdir -p /dev/pts
$b mount -t devpts devpts /dev/pts
# Some tests make connections within the VM.
$b ip link set lo up || stop "the loopback interface"
[ -c /dev/kvm ] || stop "no /dev/kvm"
$b chmod 666 /dev/kvm
for directory in proc sys dev; do
    $b mount -o move "/$directory" "/root/$directory"
done
# Not the shell of busybox, because that would use its own setpriv and timeout.
exec $b switch_root /root /bin/sh /tests/run
EOF
chmod +x "$initramfs/init"
(cd "$initramfs" && find . | busybox cpio -o -H newc 2>/dev/null) >"$work/initramfs.cpio"

# A test runs programs as other users, and the umask can forbid that.
chmod -R a+rX "$image"
truncate -s 16G "$work/disk"
mke2fs -q -F -t ext4 -E root_owner="$(id -u):$(id -g)" -d "$image" "$work/disk"
rm -rf "$image"

echo "=== $release, $planned tests, load average $(cut -d ' ' -f 1-3 /proc/loadavg)"
echo "logs: $logs"
steps=$(wc -l <"$logs/plan")
code=0
timeout --kill-after=10 $((limit * steps + 300)) "$qemu" \
    -nodefaults -no-user-config -display none -net none -no-reboot \
    -machine q35,accel=kvm -cpu host,migratable=off \
    -smp "${TEST_CPUS:-32}" -m "${TEST_MEMORY_GIB:-32}G" \
    -kernel "$kernel" -initrd "$work/initramfs.cpio" \
    -append "console=ttyS0 panic=-1" \
    -drive "file=$work/disk,format=raw,if=none,id=disk,cache=unsafe" \
    -device virtio-blk-pci,drive=disk \
    -serial "file:$logs/console.log" -serial "file:$logs/tests.log" \
    </dev/null 2>"$logs/qemu.log" &
vm=$!
wait "$vm" || code=$?
vm=
[ $code -eq 0 ] || echo "FAILED: QEMU ended with exit code $code (124: time limit), see qemu.log"

# The results count only if the tests reported them, so nothing is assumed about an early end.
failed=$code
grep -aqx "$mark kernel $release" "$logs/tests.log" || {
    echo "FAILED: the tests did not start with $release, see console.log"
    failed=1
}
grep -aqx "$mark done" "$logs/tests.log" || {
    echo "FAILED: the VM ended before all tests, see console.log"
    failed=1
}
sed -n "s/^$mark settings //p" "$logs/tests.log" | paste -sd ' '
while read -r name count _; do
    sed -n "/^$mark begin $name\$/,/^$mark end $name /p" "$logs/tests.log" >"$logs/$name.log"
    awk -v name="$name" -v count="$count" -v mark="$mark" '
        # A test can print the output of other tests, so the last result is that of the file.
        /^running [0-9]+ tests?$/ && !running { running = $2 }
        /^test result: / { passed = $4; bad = $6; ignored = $8 }
        $1 == mark && $2 == "end" { ended = 1; code = $4; seconds = $5 }
        /NOT TESTED/ { untested++ }
        /NOT MEASURED/ { unmeasured++ }
        END {
            unknown = count - passed - bad - ignored
            good = ended && code == 0 && running == count && !unknown && !bad && passed + ignored
            printf "%-6s %-16s %4d passed, %d failed, %d ignored, %d without a result", \
                good ? "ok" : "FAILED", name, passed, bad, ignored, unknown
            if (untested) printf ", %d say NOT TESTED", untested
            if (unmeasured) printf ", %d only measure and did nothing", unmeasured
            if (!ended) printf ", did not end"
            else if (code == 124 || code == 137) printf ", time limit after %d s", seconds
            else printf ", exit code %d, %d s", code, seconds
            print ""
            exit !good
        }' "$logs/$name.log" || {
        failed=1
        # The names of the tests that failed, and of those that never reported a result.
        sed -n '/^failures:$/,$p' "$logs/$name.log" >"$work/failures"
        while read -r test; do
            if grep -aqx "    $test" "$work/failures"; then
                echo "         failed: $test"
            elif ! grep -aq "^test $test\( - should panic\)\{0,1\} \.\.\. \(ok\|ignored\)" \
                "$logs/$name.log"; then
                echo "         see $name.log: $test"
            fi
        done <"$logs/$name.list" | head -n 40
    }
done <"$logs/plan"
warnings=$(grep -acE 'WARNING:|BUG:|Oops|Kernel panic|rcu.*stall|soft lockup' "$logs/console.log") || true
echo "kernel messages about problems: $warnings (console.log)"
[ "$failed" -eq 0 ] || exit 1
