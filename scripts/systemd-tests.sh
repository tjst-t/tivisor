#!/bin/sh
# Tests the units in examples/systemd/ as services of the system: users, devices, files, limits, the
# end of a VM, and saving and restoring it, also across a restart of the host. Also runs the commands
# of docs/systemd.md.
#
#   scripts/systemd-tests.sh [plain|variables]
#
# "variables" are the VMs that keep their UEFI variables, and "plain" all others. Without an argument,
# this runs both, one after the other, each in a new VM.
#
# The "host" is a VM with Debian 13 (Linux 6.12, systemd 257), so nothing changes on this host, and
# this needs no privileges. TiVisor runs in that VM, which needs nested virtualization. The VM has
# no network. It needs 8 GiB of memory, at most 5 GiB for temporary files, about 25 minutes for each kind, a
# download of 420 MB the first time, scripts/fetch-test-kernel.sh, scripts/build-firmware.sh (for
# "variables" also `scripts/build-firmware.sh variables`), and QEMU. The script does not start if other
# tools are missing.
#
# scripts/systemd-tests-in-vm.py has the tests, and scripts/systemd-variables-tests-in-vm.py those for
# "variables". The exit code is 0 only if all of them have
# succeeded. The logs stay in .tmp/systemd-tests/. Settings in the environment:
#   QEMU            the program, by default qemu-system-x86_64
#   TEST_DIRECTORY  for the disks of the VM and other temporary files, by default .tmp/systemd-tests/.
#                   Not /dev/shm, which would take the memory of the host. The downloaded image and the logs stay in .tmp/
#   TEST_LIMIT      seconds for everything, by default 3600
set -eu

fail() {
    echo "error: $*" >&2
    exit 1
}

# The checksum comes from the list SHA512SUMS next to the image.
image=debian-13-generic-amd64-20261217-2695.qcow2
url=https://cloud.debian.org/images/cloud/trixie/20261217-2695/$image
checksum=9f1a8c1fbca490070086a4c815400a9e6da6815aabe14cc855f295177feb51b4d24eb88beeafcd8979231f7b0571b03cea264aa4a1c4eb8e18fcbcf8fb953c96

if [ $# -eq 0 ]; then
    code=0
    for kind in plain variables; do
        echo "== scripts/systemd-tests.sh $kind"
        sh "$0" "$kind" || code=1
    done
    exit "$code"
fi
kind=$1
case $#$kind in 1plain | 1variables) ;; *) fail "the only argument is plain or variables" ;; esac
# The tests change the machine that they run on, so they only run on one with this serial number.
mark=$(sed -n 's/^MARK = "\(.*\)"$/\1/p' "$(dirname "$0")/systemd-tests-in-vm.py")
[ -n "$mark" ] || fail "there is no MARK in systemd-tests-in-vm.py"
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
qemu=${QEMU:-qemu-system-x86_64}
PATH=$PATH:/usr/sbin:/sbin
for tool in "$qemu" qemu-img qemu-io curl genisoimage busybox cpio gzip sha512sum mke2fs; do
    command -v "$tool" >/dev/null || fail "there is no $tool"
done
[ -f .tmp/test-kernel/vmlinuz ] || fail "run scripts/fetch-test-kernel.sh first"
[ -f .tmp/firmware/OVMF.fd ] || fail "run scripts/build-firmware.sh first"
[ "$kind" = plain ] || [ -f .tmp/firmware/OVMF-variables.fd ] ||
    fail "run scripts/build-firmware.sh variables first"
[ -r /dev/kvm ] && [ -w /dev/kvm ] || fail "there is no access to /dev/kvm"
cat /sys/module/kvm_*/parameters/nested 2>/dev/null | grep -qi '^[y1]' ||
    fail "KVM on this host does not offer nested virtualization"

store=$root/.tmp/systemd-tests
logs=$store/$(date +%Y%m%d-%H%M%S)-$kind-$$
mkdir -p "$logs"
work=$(mktemp -d "${TEST_DIRECTORY:-$store}/systemd-tests.XXXXXX")
vm=
clean() {
    # A second signal does not stop this, and not `rm` either.
    trap '' HUP INT TERM
    if [ -n "$vm" ]; then
        kill "$vm" 2>/dev/null || true
        wait "$vm" || true
    fi
    rm -rf "$work"
}
trap clean EXIT
# `timeout` sends its signal twice. The second one must not end this before everything is removed.
trap 'trap "" HUP INT TERM; exit 129' HUP
trap 'trap "" HUP INT TERM; exit 130' INT
trap 'trap "" HUP INT TERM; exit 143' TERM

matches() {
    echo "$checksum  $1" | sha512sum --check --status 2>/dev/null
}
if ! matches "$store/$image"; then
    curl --fail --silent --show-error --location --max-time 1200 --output "$work/image" "$url"
    matches "$work/image" || fail "wrong checksum of $url"
    mv "$work/image" "$store/$image"
fi

cargo build --release -p tivisor -p tivisor-launch -p tivisor-variables

# What the tests need, as a disk.
files=$work/files
mkdir "$files"
cp target/release/tivisor .tmp/firmware/OVMF.fd .tmp/test-kernel/vmlinuz examples/systemd/* \
    docs/systemd.md scripts/systemd-tests-in-vm.py "$files/"
if [ "$kind" = variables ]; then
    cp target/release/tivisor-launch target/release/tivisor-variables .tmp/firmware/OVMF-variables.fd \
        .tmp/firmware/OVMF-variables.fd.info scripts/systemd-variables-tests-in-vm.py "$files/"
fi

# A guest without a power button and with a known use of memory and CPU time.
guest=$work/guest
mkdir "$guest"
cp "$(command -v busybox)" "$guest/busybox"
cat >"$guest/init" <<'EOF'
#!/busybox sh
b=/busybox
$b mkdir -p /proc /sys /dev /m
$b mount -t proc proc /proc
$b mount -t sysfs sys /sys
$b mount -t devtmpfs dev /dev
$b echo "GUEST start"
for word in $($b cat /proc/cmdline); do
    case $word in
    guest=fill)
        # Everything except for what the kernel needs. Not zeros, because a save skips those.
        set -- $($b grep MemAvailable /proc/meminfo)
        $b mount -t tmpfs -o size=100% tmpfs /m
        $b tr '\000' x </dev/zero | $b head -c $(($2 / 1024 - 40))m >/m/file
        $b echo "GUEST filled"
        ;;
    guest=busy)
        for _ in 1 2 3 4; do while :; do :; done & done
        $b echo "GUEST busy"
        ;;
    guest=write)
        $b tr '\000' x </dev/zero | $b head -c 48m | $b dd of=/dev/vdb bs=4096 conv=fsync &&
            $b echo "GUEST written"
        ;;
    esac
done
while :; do $b sleep 1000; done
EOF
chmod +x "$guest/init"
(cd "$guest" && find . | cpio --quiet -o -H newc | gzip) >"$files/guest.cpio.gz"

# The settings of the Debian guest in the VM: it counts, and says which boot it is. It says nothing before
# it reacts to the power button, so the tests can stop it as soon as they have seen its first line. Without
# a limit for the start of this service, because such a guest can need minutes.
mkdir "$work/inner" "$work/outer"
echo 'instance-id: inner' >"$work/inner/meta-data"
cat >"$work/inner/network-config" <<'EOF'
version: 2
ethernets:
  nic0:
    match: {macaddress: "52:54:00:12:34:56"}
    addresses: [10.0.0.2/24]
EOF
cat >"$work/inner/user-data" <<'EOF'
#cloud-config
write_files:
  - path: /etc/systemd/system/count.service
    content: |
      [Unit]
      # The tests need what this one does at the end.
      After=slow.service
      [Service]
      TimeoutStartSec=infinity
      ExecStartPre=/bin/sh -c 'until journalctl -b -o cat -u systemd-logind | grep -q "^Watching system buttons .*Power Button"; do sleep 0.5; done'
      ExecStart=/bin/sh -c 'n=0; while :; do n=$$((n+1)); echo "GUEST $$(cut -c1-8 /proc/sys/kernel/random/boot_id) $$n" >/dev/ttyS0; sleep 1; done'
      [Install]
      WantedBy=multi-user.target
  # The shutdown takes 100 seconds if the host has this address at that time.
  - path: /etc/systemd/system/slow.service
    content: |
      [Unit]
      After=systemd-networkd.service
      [Service]
      Type=oneshot
      RemainAfterExit=yes
      ExecStart=/bin/true
      ExecStop=/bin/sh -c '! ping -c1 -W1 10.0.0.9 || sleep 100'
      TimeoutStopSec=200
      [Install]
      WantedBy=multi-user.target
runcmd:
  # The tests can reset the guest as soon as it counts, and it must count again after that.
  - [systemctl, enable, count.service, slow.service]
  - [sync]
  - [systemctl, start, --no-block, count.service, slow.service]
EOF
if [ "$kind" = variables ]; then
    # Each boot adds 1 to a UEFI variable, and says the number. The first bytes are its attributes. `tail`
    # cannot read such a file itself.
    cat >"$work/variable" <<'EOF'
      ExecStartPre=/bin/sh -c 'f=/sys/firmware/efi/efivars/Boots-6b1f0f52-7a3e-4c53-8f0e-3b1c5b0f7a11; n=$$(cat $$f 2>/dev/null | tail -c +5); chattr -i $$f 2>/dev/null; n=$$((n+1)); printf "\\007\\000\\000\\000$$n" >$$f; echo "GUEST boots $$n" >/dev/ttyS0'
EOF
    sed -i "/path: .*count.service/,/ExecStartPre=/{/ExecStartPre=/r $work/variable
}" "$work/inner/user-data"
    grep -q 'GUEST boots' "$work/inner/user-data" || fail "the guest does not have the variable"
fi
genisoimage -quiet -output "$files/seed.iso" -volid cidata -joliet -rock "$work/inner"

echo 'instance-id: outer' >"$work/outer/meta-data"
echo 'network: {config: disabled}' >"$work/outer/network-config"
cat >"$work/outer/user-data" <<'EOF'
#cloud-config
write_files:
  - path: /etc/systemd/system/systemd-tests.service
    content: |
      [Unit]
      After=multi-user.target
      [Service]
      Type=exec
      # An error of the script itself, also in console.log.
      StandardError=journal+console
      ExecStart=/usr/bin/python3 /srv/systemd-tests-in-vm.py
      [Install]
      WantedBy=graphical.target multi-user.target
mounts:
  - [LABEL=tests, /srv, ext4, ro]
runcmd:
  - [systemctl, disable, systemd-networkd-wait-online.service]
  - [systemctl, enable, systemd-tests.service]
  - [systemctl, start, --no-block, systemd-tests.service]
EOF
genisoimage -quiet -output "$work/outer.iso" -volid cidata -joliet -rock "$work/outer"

# The disk of the VM contains the disks of the guests. The second one is the image again, for the
# guests. Neither changes the image. Without its partition table, the VM does not start from the
# second one; the tests write the table back.
qemu-img create -q -f qcow2 -b "$store/$image" -F qcow2 "$work/disk" 16G
qemu-img create -q -f qcow2 -b "$store/$image" -F qcow2 "$work/block" 3G
qemu-img dd -f qcow2 -O raw bs=17408 count=1 "if=$store/$image" "of=$files/partitions"
qemu-io -f qcow2 -c 'write -P 0 0 17408' "$work/block" >/dev/null

truncate -s 96M "$work/files.img"
mke2fs -q -F -t ext4 -L tests -d "$files" "$work/files.img"

echo "logs: $logs"
code=0
# No file of the VM gets larger than 3.5 GiB. The unit is 512 bytes.
ulimit -f 7340032
timeout --kill-after=10 "${TEST_LIMIT:-3600}" "$qemu" \
    -nodefaults -no-user-config -display none -vga std -nic none \
    -machine q35,accel=kvm -cpu host,migratable=off -smp 8 -m 8G \
    -smbios "type=1,serial=$mark" \
    -drive "file=$work/disk,format=qcow2,if=none,id=disk,cache=unsafe,discard=unmap" \
    -device virtio-blk-pci,drive=disk \
    -drive "file=$work/block,format=qcow2,if=none,id=block,cache=unsafe" \
    -device virtio-blk-pci,drive=block,serial=guest-disk \
    -drive "file=$work/files.img,format=raw,if=none,id=files,readonly=on" \
    -device virtio-blk-pci,drive=files \
    -drive "file=$work/outer.iso,format=raw,if=none,id=seed,readonly=on" \
    -device virtio-blk-pci,drive=seed \
    -serial "file:$logs/console.log" -serial "file:$logs/tests.log" \
    </dev/null 2>"$logs/qemu.log" &
vm=$!
wait "$vm" || code=$?
vm=
# The serial port ends its lines with CR and LF.
tr -d '\r' <"$logs/tests.log" >"$logs/results.txt"
grep -a '^\(==\|ok\|FAILED\|NOT TESTED\|     \)' "$logs/results.txt" || true
[ "$code" -eq 0 ] || fail "QEMU ended with exit code $code (124: time limit), see qemu.log"
grep -aqx 'all tests have ended, 0 failed' "$logs/results.txt" ||
    fail "not all tests have succeeded, see results.txt and console.log"
echo "All tests have succeeded."
