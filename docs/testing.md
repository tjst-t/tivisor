# Tests

This page is for developers. The tests need the source, not only a release archive.

## Before a release

Run all of these with the commit of the release, and keep the results. The program must be the one of the archive, so `scripts/build-release.sh --test` builds that and tests it. The times are from a host with 72 threads that also had other work.

| Command | What it covers | Time | Needs |
|---|---|---|---|
| `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps` | Format, warnings, and the links in the documentation of the code | 1 minute | |
| `scripts/build-release.sh --test` | Builds the archive, and runs the normal tests with its program | 15 minutes | |
| `cargo test` | The same tests with the checks of a debug build, for example for forbidden system calls | 10 minutes | |
| `scripts/long-tests.sh` | Long tests: clocks, interrupts, saving and restoring many times | 2 hours | 16 GiB of memory, and `scripts/build-firmware.sh variables` |
| `TEST_AS_ROOT=1 TEST_NAME=tests::power_loss::stored_variables_survive_a_loss_of_power scripts/test-on-kernel.sh 6.12` | The files with UEFI variables after a simulated loss of power | 10 minutes | Nested virtualization, QEMU |
| `scripts/tap-tests.sh` | Network interfaces of the host | some minutes | User namespaces, or `sudo` |
| `scripts/release-compat.sh --new PROGRAM`, with the program of the archive | VMs that the earlier releases have saved continue in this one. Not for the first release, because the table in the script is empty | 1 minute for each release | User namespaces for the network interfaces, and curl |
| `scripts/varlink-tests.sh` | The management API with `varlinkctl` | 1 minute | systemd 255 |
| `scripts/uapi-tests.sh` | The definitions for device assignment, which no VM uses yet | 1 minute | A C compiler, and the headers of Linux (package `linux-libc-dev`) |
| `scripts/console-tests.py` | Ubuntu at the serial console | 7 minutes | tmux |
| `scripts/systemd-tests.sh` | The examples for systemd, and the commands of their page | 1 hour | Nested virtualization, QEMU |
| `scripts/test-on-kernel.sh 6.12` and `6.18` | The normal tests on older kernels | 30 minutes to 1 hour each | Nested virtualization, QEMU |
| `TEST_AS_ROOT=1 TEST_NAME=start::one_more_user_can_connect scripts/test-on-kernel.sh 6.12` | `--api-user` | 5 minutes | The same |
| `TEST_AS_ROOT=1 TEST_NAME=start::root_keeps_no_privileges scripts/test-on-kernel.sh 6.12` | That `tivisor` gives up the privileges of root | 5 minutes | The same |
| The tests of `tivisor-launch` [below](#tivisor-launch), with `scripts/test-on-kernel.sh 6.12` | The start of the VMM as another user, its devices, and the limits | 5 minutes | The same, and `scripts/build-firmware.sh` |
| `TEST_NAME=linux_does_not_notice_that_the_host_had_no_space scripts/test-on-kernel.sh 6.12` | `--write-errors pause` on a full file system | 5 minutes | The same |
| `HUGE_PAGES_2M=1024 HUGE_PAGES_1G=4 TEST_AS_ROOT=1 TEST_NAME=NAME scripts/test-on-kernel.sh 6.12`, for each NAME [below](#the-tests-one-by-one) | RAM in reserved pages (hugetlb) | up to 5 minutes each | The same |
| The commands of [the README](../README.md#get-tivisor) and [Try TiVisor with Ubuntu](try-ubuntu.md), on a fresh Debian 13, once with the source and once with the archive | What a new user does | 1 hour | A VM |

These are not covered by any test: AMD CPUs, physical hosts with a kernel other than Linux 7.0, and a power failure of a host.

## The tests one by one

The tests need a host that passes `cargo run -- check`, a Linux kernel from an official Ubuntu package, and the UEFI firmware:

```sh
scripts/fetch-test-kernel.sh   # needs curl and dpkg-deb, stores the kernel and two drivers in .tmp/
scripts/build-firmware.sh      # see docs/uefi.md
cargo test
```

A test with an ownership record can fail once in a while with `the VM is already running or starting on this host` (`Running`), although nothing else uses it: `systemd-tmpfiles-clean.service` locks each directory in `/tmp` for a moment while it looks for old files, usually once a day. `systemctl show systemd-tmpfiles-clean.service -p ExecMainStartTimestamp` tells when that was. If it is not the same moment, look for another reason.

The tests that add and remove devices while Linux runs need a static BusyBox (package `busybox-static`), and the ones of the ACPI code behind that need `acpiexec` (package `acpica-tools`). Without these programs, they say `NOT TESTED`, which `cargo test` hides, and succeed. To use another kernel for the first ones, name it, and a directory with the drivers that it does not contain. The drivers are loaded in the order of their file names:

```sh
TIVISOR_TEST_KERNEL=FILE TIVISOR_TEST_MODULES=DIR cargo test --lib hotplug_linux -- --nocapture
```

The tests of the disks also need `mke2fs` (package `e2fsprogs`), and a `target` directory on a file system with direct I/O in units of 512 bytes, such as ext4 on most disks.

Without KVM, the kernel, the firmware or one of these, the affected tests fail; they are never skipped.

If the disk has little space but the host has much free memory, the results of the builds can be on a tmpfs. Only replace these two directories, and only when nothing is built or tested, because `target/tmp` has the disks of some tests and has to stay on the disk. Use another directory for each working tree:

```sh
cargo clean
mkdir -p -m 700 /dev/shm/tivisor-build-NAME
mkdir -p /dev/shm/tivisor-build-NAME/debug /dev/shm/tivisor-build-NAME/release target
ln -s /dev/shm/tivisor-build-NAME/debug target/debug
ln -s /dev/shm/tivisor-build-NAME/release target/release
```

At the end, run `cargo clean` and also delete `/dev/shm/tivisor-build-NAME`: `cargo clean` only removes the links, and the files would keep their memory. The unit tests of the disks (`disk_file.rs`, `virtio/tests/disk*.rs` and others) create their disks next to the test program, so with these links they test a tmpfs. After a change to the disks, also run them with a normal `target` directory.

The tests that compare large PCI BARs with the firmware need a CPU with at least 46 physical address bits, and support for 1 GiB pages. With less, they test only what is possible, and say `NOT TESTED`, which `cargo test` hides. After changes to `bars.rs` or to the firmware, run them on such a host, also with many more random VMs than usual. This takes about 40 minutes:

```sh
TIVISOR_BAR_CASES=400 cargo test --lib firmware::tests::bars -- --nocapture
```

Some of the unit tests also run in Miri, which finds undefined behavior in `unsafe` code. It has no KVM and no shared memory, so the code for it (`cfg(miri)`) leaves some parts out. `cargo test` does not compile that code, so after a change to it, or to `memory`, `virtqueue`, `saved` or `ownership`, check that it still compiles:

```sh
scripts/miri.sh                # only compiles, less than a minute
scripts/miri.sh dirty::        # runs the tests with this in their name, needs a nightly Rust with Miri
```

Some tests take minutes, so `cargo test` shows them as ignored. This runs all of them, which takes about two hours (more on a very busy host), and shows the exit code and the time of each part at the end:

```sh
scripts/long-tests.sh          # needs 16 GiB of available memory, and 4 GiB in /tmp
scripts/long-tests.sh clock    # only one part, here the long tests in tests/clock.rs
scripts/long-tests.sh variables    # the UEFI variables: the store, the messages, and Linux with both programs, about 30 minutes
```

The steps `lib`, `uefi` and `variables` also need the second image of the firmware, for VMs that keep their UEFI variables:

```sh
scripts/build-firmware.sh variables    # some minutes
```

### Random inputs

Some tests make large numbers of inputs that are nearly right, as a malicious guest or client could, and compare what happens with a model of the specification. All of them except `virtqueue::tests::random` run in a process of their own, where every panic is a failure, also one that only stops a device. These are failures too: the process ends with a signal, a case takes more than 30 seconds (with its start and its end), the process uses too much memory, or the test reaches one of its listed cases too rarely.

| Inputs | Test | What it compares |
|---|---|---|
| Rings and chains of a virtqueue | `virtqueue::tests::random` | Each result, the whole RAM and the record of changed pages |
| Requests to a disk | `virtio::tests::disk::input` | The status, the length, the RAM, the record of changed pages, the content of the disk, and what the host is asked to do. With many requests at once, this is exact for each request that shares no place in the RAM or on the disk with another one that changes it. For the others, each possible order is right |
| Frames, buffers and commands for a network interface | `virtio::tests::net::input` | The frames on both sides, the lengths, the results, the RAM, the record of changed pages, the offloads and the counters. In some steps, another vCPU changes the headers and commands while the device reads them. Then the host may still get only what the driver is allowed to ask for |
| Registers, queues and the configuration space of an entropy device, two disks and a network interface, by two vCPUs at once, while the VM is stopped, continued, saved and restored | `virtio::tests::net::operations` | No access and no stop waits forever. The devices write only to their own buffers, and nothing while they are stopped or without the bus master bit. A restored device has the same state. In half of the cases, one disk has a good driver instead. Each of its requests ends exactly once and with its own data, also if it waits while the VM is stopped or moves. At the end, a good driver can use all devices |
| The ports and addresses of the devices that do not move (serial port, clock, power management, hotplug registers, firmware configuration, UEFI variables), and the configuration space, BARs and MSI-X of PCI devices, also behind ports | `input_tests::platform::random_accesses` | The result of each access, the RAM, the BARs that respond, the messages, and what the VMM is asked to do. A state that is saved and restored is the same |
| The same by two vCPUs at once, while the host presses the power button or asks for a device | `input_tests::platform::two_vcpus` | No access panics or waits forever, and no DMA goes to other RAM. After that, a driver sets every register, and everything works again as specified |
| Requests to the management API: JSON, parameters, file descriptors, connections, repeated requests, jobs, events and the end of the VM | `api::tests::input` | Each reply, what the VM is asked to do, which connections stay, and that every descriptor is closed |
| The same to a real server, by six clients at once that can go away at any moment | `api::tests::input::threads` | Each question gets one reply of the right form, nobody waits forever, and no connection, descriptor or console stays in use |

`cargo test` runs a short version with fixed seeds, and `scripts/long-tests.sh lib` a long one with new seeds. `TIVISOR_SECONDS` or `TIVISOR_CASES` changes how much each of them does. Other tests do not use these variables. With `TIVISOR_CASES`, nothing checks how often the test reaches its listed cases:

```sh
TIVISOR_SECONDS=20 scripts/long-tests.sh lib      # shortens only the tests in this table
TIVISOR_SECONDS=3600 cargo test -p tivisor --lib disk::input -- --ignored --nocapture
```

After a failure, the test looks for the case, leaves out steps that do not matter, and prints the command that repeats it (`TIVISOR_SEED`, `TIVISOR_CASES=1` and `TIVISOR_KEEP`). If the failure depends on the order of the threads, the seed alone does not repeat it. Then the steps before the failure are all that there is. With "has not ended", the output also shows the load of the host and where each thread waits, because a very busy host can be the reason.

**If one of these tests fails and a guest or a client could do harm with that, do not publish the seed or the steps. See [SECURITY.md](../SECURITY.md).**

The models do not share code with what they check, except for the following. A mistake there stays hidden:

- How a guest address becomes an address of the host (`GuestMemory`), and that RAM can have several ranges. Only the tests in `virtqueue` and `memory` cover that.
- The offsets of the registers of a virtio device.
- The disk of these tests has 128 KiB. So they do not notice whether the limit of 64 MiB for one range of DISCARD or WRITE_ZEROES works, because the end of the disk always comes first.
- Two threads can change the offloads of a network interface and its frames at the same time. Then the test accepts any frames until the next reset.
- What the configuration space has at the start, and the largest transfer of the firmware configuration (1 MiB).

`input_tests::platform` does not compare the lines to the IOAPIC (serial port, clock, power management), nor the IOAPIC itself. The tests of these devices and `save_restore_stress` do. The control thread of the VMM is not a part of it: what an access makes it do is only compared, and resets and the end of the VM are not carried out.

`api::tests::input` uses a VM of its own, which only says what it was asked. So it does not test the real operations, and the time of the connections is not the real one. It shares the types of the results, and a few small functions of the other tests of the API, with them. Its second test does not limit how often a client may ask. It does not look at the content of the replies, because nobody knows the order of the requests.

With several threads (`operations` and `two_vcpus`), nobody knows which request the devices see first. So except for the good driver, the test does not notice a request that is lost, done twice or answered wrongly, as long as the devices still work after a reset. The tests in `virtio` with fixed steps look for that, and so does `io_stress`, where a guest checks its own data while the VM moves.

The tests of the disk and the network interface do not look at these:

- Interrupts that the device sends too often, and when it sends them with the event index.
- Errors of the host for a disk, and a FLUSH that fails. `operations` makes such errors, but does not compare the results.
- The order in which several FLUSH requests end.
- A driver that offers a descriptor again while the device still has it. The tests cannot say then which of the two requests ended. `virtqueue::tests` has the rules for that.
- If a request writes to its own ring, or to another place where the result is open, the test takes over all of the RAM after that step. So it does not notice a wrong write in the same step.

These inputs have no such test yet:

- Accesses by the real instructions of a guest, in a whole machine with its real threads and files. KVM splits some of them, and the tests above call the code of the devices instead.
- Devices that are attached and detached while the guest uses them.

Other tests with many random inputs are `tivisor-variables` (requests for UEFI variables) and the tests of saved data and of the RAM file. None of the tests in the table has run for many hours yet.

The tests with a real tap interface are separate, because they need the permission to create one:

```sh
scripts/tap-tests.sh           # needs ip, tc, unshare and setpriv
```

The script creates the interfaces in a new network namespace, which ends with it, so the network of the host does not change. If the host does not allow user namespaces, the script says so and uses `sudo` for that step. The tests themselves run without privileges. `cargo test` never uses `sudo`. It covers most of the same code with sockets instead of a tap.

`scripts/tap-tests.sh --measure ROUNDS NAME=PROGRAM...` runs no tests. In the same kind of namespace, it measures the speed of one and two interfaces with each of the programs, for example with a `tivisor` from before and after a change. This takes about a minute for each program and round, or a few seconds with one of the loads (`--only`).

After a change to what a VM saves, or to what a guest finds, `cargo test` can fail with a list of the differences. The message says what to do. [Chapter 1.4 of the format](spec/01-vm-execution/04-saved-state.md) (Japanese) says what this test cannot find. To see whether the VMs of an older version still continue, use two programs:

```sh
scripts/release-compat.sh --old PROGRAM                     # continues with the current source
scripts/release-compat.sh --old PROGRAM --new PROGRAM --without-network
```

One test uses the management API with `varlinkctl` (systemd 255 or newer), which not every host has:

```sh
scripts/varlink-tests.sh
```

To see whether the commands of an older release work with this version, also while there are jobs of a kind that the release does not know, name its program. Without that, the test says `NOT TESTED`:

```sh
TIVISOR_OLD_CLIENT=PROGRAM cargo test -p tivisor --lib -- --ignored --nocapture an_older_client
```

Another one compares the definitions of VFIO and iommufd in the source with the headers of Linux. `cargo test` only compares them with fixed values:

```sh
scripts/uapi-tests.sh                    # needs cc, linux/vfio.h and linux/iommufd.h
UAPI_HEADERS=DIR scripts/uapi-tests.sh   # with the headers of another version, in DIR/linux
```

Another script uses Ubuntu only through the serial console: the boot menu, the login, editors, and the [repairs](serial-console.md#repairing-a-guest-at-the-serial-console). It uses tmux to see the screen, takes about 7 minutes, and downloads 600 MB the first time:

```sh
scripts/console-tests.py       # needs tmux, python3, and what scripts/try-ubuntu.sh needs, but no sudo
```

The [units for systemd](systemd.md) are tested in a VM with Debian 13, so the host does not change. This takes about an hour, and downloads 420 MB the first time:

```sh
scripts/build-firmware.sh variables   # only once, for the VMs that keep their UEFI variables
scripts/systemd-tests.sh              # needs nested virtualization, QEMU, 8 GiB of memory, and 5 GiB of disk space
```

`scripts/systemd-tests.sh plain` tests only the VMs of `tivisor@.service`, and `scripts/systemd-tests.sh variables` only those of `tivisor-launch@.service`. After changes to `tivisor-launch`, to `tivisor-variables`, or to the order of a start or a restore with variables, run the second one. Both put their temporary files below `.tmp/`; `TEST_DIRECTORY=/dev/shm` puts them into memory instead.

To run the tests with the KVM of another version of Linux, in a VM on this host:

```sh
scripts/test-on-kernel.sh 6.12         # what `cargo test` runs, without the documentation tests
scripts/test-on-kernel.sh 6.18 clock   # long tests, named as for long-tests.sh
```

All tests need up to 6 GB of disk space in `.tmp/` until they end. On a host with little disk space and much memory, `TEST_DIRECTORY=/dev/shm` puts these files into memory.

One test needs root to become other users. Elsewhere, it succeeds without testing anything, and only says `NOT TESTED`, which `cargo test` hides without `-- --nocapture`. So run it in that VM after changes to `--api-user` or `--api-fd`:

```sh
TEST_AS_ROOT=1 TEST_NAME=start::one_more_user_can_connect scripts/test-on-kernel.sh 6.12
```

An ordinary user has no capabilities, so only root can show that `tivisor-variables` gives them up. After changes to its restrictions:

```sh
TEST_AS_ROOT=1 TEST_NAME=the_process_has_restrictions scripts/test-on-kernel.sh 6.12
TEST_AS_ROOT=1 TEST_NAME=keep::both_processes_have_restrictions scripts/test-on-kernel.sh 6.12
```

<a id="tivisor-launch"></a>`tivisor-launch` starts as root, and its tests create taps, block devices and control groups. They run only in that VM, one at a time. They need both images of the firmware, `scripts/build-firmware.sh` and `scripts/build-firmware.sh variables`. Run all of them after a change of `tivisor-launch`, because `cargo test` cannot replace them. For example, only `root::variables::only_its_own_user_can_change_the_process_and_the_store` notices if a program or a directory of another user is accepted:

```sh
for test in root::nothing_of_root_is_left root::a_failure_at_any_time_leaves_nothing_unknown \
    root::only_saved_data_of_the_operator_are_used \
    root::wrong_devices_are_refused root::the_user_must_not_have_another_process \
    root::a_child_that_does_not_end_is_killed root::a_limit_without_an_effect_is_noticed \
    root::a_session_keyring_that_stays_is_told \
    root::variables::only_its_own_user_can_change_the_process_and_the_store \
    root::variables::a_program_that_starts_too_late_ends \
    root::variables::a_process_that_has_ended_stays_only_as_long_as_the_vmm \
    root::variables::linux_keeps_its_variables_with_three_users \
    root::variables::whoever_ends_first_no_process_is_left \
    root::variables::nothing_is_left_without_a_vmm \
    root::limits_of_real_control_groups_are_found root::linux_runs_with_a_disk_and_a_network \
    tests::a_directory_of_the_effective_user_is_not_safe without_root_less_has_to_be_wanted; do
    TEST_CPUS=8 TEST_MEMORY_GIB=8 TEST_AS_ROOT=1 TEST_NAME=$test scripts/test-on-kernel.sh 6.12 || break
done
```

`tivisor` and `tivisor-variables` with two users, without `tivisor-launch`, need `scripts/build-firmware.sh variables`:

```sh
TEST_CPUS=8 TEST_MEMORY_GIB=8 TEST_AS_ROOT=1 TEST_NAME=users::each_program_has_its_own_user scripts/test-on-kernel.sh 6.12
```

The tests of the store of the UEFI variables, without the one with the loss of power, also run in that VM, in about 15 minutes:

```sh
scripts/test-on-kernel.sh 6.12 variables
```

Another one needs root to use its own process as a disk, with the kernel module `nbd`. It keeps all requests of a real ext4, makes the disk as it can be after a loss of power at each moment, and starts from it. The size of the VM can be smaller:

```sh
TEST_CPUS=8 TEST_MEMORY_GIB=8 TEST_AS_ROOT=1 TEST_NAME=tests::power_loss::stored_variables_survive_a_loss_of_power scripts/test-on-kernel.sh 6.12
```

This needs nested virtualization, QEMU, and 32 GiB of memory by default. The script lists what else it needs, and does not change the host. The KVM of the host is still involved, so this does not replace a test on a physical host.

The kernel in that VM does not give 2 MiB pages for shared memory by default. `SHMEM_ENABLED` changes this setting, only in the VM. These are the tests of the RAM with such pages:

```sh
SHMEM_ENABLED=advise TEST_NAME=memory::huge_pages::tests::ram_on_demand_depends_on_the_host scripts/test-on-kernel.sh 6.12
```

The tests of `--memory-allocation hugetlb-2m` and `hugetlb-1g` need pages that the host has reserved. Elsewhere, most of them say `NOT TESTED` and succeed. `HUGE_PAGES_2M` and `HUGE_PAGES_1G` reserve such pages, only in that VM, and root can also change their number and limit them with a cgroup:

```sh
HUGE_PAGES_2M=1024 HUGE_PAGES_1G=4 TEST_AS_ROOT=1 TEST_NAME=a_limit_of_the_cgroup_is_an_error_before_the_guest_runs scripts/test-on-kernel.sh 6.12
```

The others are `a_reset_waits_until_the_memory_of_its_pages_is_back`, `pages_whose_number_is_unknown_give_a_warning`, `a_vm_can_use_pages_that_the_kernel_adds`, `more_pages_than_the_memory_of_the_host_are_refused`, `a_restore_needs_enough_reserved_pages`, `memory::hugetlb::tests::every_range_gets_its_pages`, `every_reset_returns_the_pages_and_takes_new_ones`, `linux_runs_in_reserved_pages`, `a_reset_without_pages_is_an_error`, `a_guest_continues_in_other_pages`, `memory::hugetlb::tests::ram_gets_all_of_its_pages` and `saved::ram::tests::ram_in_reserved_pages_is_saved_and_read`. Run all of them after changes to `memory/hugetlb.rs` or to how the RAM is allocated or saved.

This one compares the time of `--memory-allocation prepared` with the method before it was made faster. The VM needs 26 GiB for it, and without `TIVISOR_MEASURE` or with too little memory, it only says `NOT MEASURED`:

```sh
TIVISOR_MEASURE=1 TEST_MEMORY_GIB=26 TEST_CPUS=16 TEST_NAME=memory::huge_pages::tests::measure_the_time_to_prepare scripts/test-on-kernel.sh 6.12 lib
```

Tests that only measure run if `TIVISOR_MEASURE` is set. See [`measure.rs`](https://github.com/tjst-t/tivisor/blob/main/crates/tivisor/tests/common/measure.rs).

To measure the speed of disks and network interfaces, see the start of [`measure-io.py`](https://github.com/tjst-t/tivisor/blob/main/scripts/measure-io.py). The results so far are in [06-queues.md](spec/04-devices/06-queues.md) (Japanese).

## Waiting in tests

A test must not sleep for a fixed time and then assume that something has happened. On a busy host, a process, a thread or a vCPU can need seconds for what usually takes a millisecond, and then the test fails although TiVisor is right, or it succeeds without having tested anything. Wait for one of these, with a limit of a minute or more:

- A state that the program under test has reached, for example `"activity":"ending"` in `tivisor status`.
- A message that only the program under test writes, and only then. If the same message has come before, count them.
- A call that it makes to a fake program or a hook of the test, if nothing else shows that it waits already.

The condition must come from the program under test, and not from the test itself, or it is also true if the program is wrong.

A fixed time is right in these cases:

- The test shows that something does not happen. First wait as above until it could happen, and only then look for a moment. On a busy host, this can miss a mistake, but it does not fail.
- The time is what the test is about, or it only repeats a look.

If TiVisor itself has a limit, such as the 5 seconds for the ownership record at the end, the test can be too slow to come before it. Then measure the time, and repeat the test if it was too slow. Do not accept the other result.
