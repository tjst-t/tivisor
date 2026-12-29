//! Loads a disk or a network interface, and measures how fast it is. Not a part of the product.
//!
//! The same program runs on the host and as the only program of a guest, so that both do the same.
//! `scripts/measure-io.py` uses it. Each measurement prints one line that begins with `RESULT`.
//!
//! DEPTH requests are in flight in total. With `aio`, JOBS threads share them. With `sync`, JOBS is
//! ignored, and each request has a thread. Each thread with a sequential load has a part of the
//! disk, so there are several sequential streams.
//!
//! **`disk PATH write` overwrites the file or the device without a question, and what was in it is
//! lost.** So does `check PATH`. Only use a path whose content nobody needs.
//!
//! ```text
//! io_load disk PATH read|write random|sequential BLOCK DEPTH JOBS SECONDS aio|sync
//!                             `write` overwrites PATH
//! io_load check PATH          tests the program itself, and overwrites PATH
//! io_load beside LOAD -- LOAD  measures the second one while the first one runs, which has to be
//!                             at least 2 seconds longer. Each is `disk ...` or `net ...`
//! io_load serve ADDRESS:PORT  the other side of the next one
//! io_load net ADDRESS:PORT tcp-up|tcp-down|udp-up|udp-down|rtt SIZE STREAMS SECONDS
//!                             several addresses with commas share the streams
//! io_load                     as the first process of a guest: runs the lines of /plan
//! ```

use std::alloc::{Layout, alloc_zeroed};
use std::cell::{Cell, RefCell};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::sync::Barrier;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

thread_local! {
    /// What runs at the same time as the loads of this thread.
    static BESIDE: RefCell<Option<String>> = const { RefCell::new(None) };
    /// This thread only disturbs another one, and prints nothing.
    static IS_QUIET: Cell<bool> = const { Cell::new(false) };
}

/// What happens before this does not count.
const WARM_UP: Duration = Duration::from_millis(500);

/// Counts durations. The error of a value is at most 1/64 of it.
#[derive(Clone)]
struct Histogram {
    counts: Vec<u64>,
    total: u64,
    sum: u128,
}

impl Histogram {
    const FINE: u32 = 5;

    fn new() -> Self {
        Self {
            counts: vec![0; 64 << Self::FINE],
            total: 0,
            sum: 0,
        }
    }

    fn index(nanoseconds: u64) -> usize {
        let value = nanoseconds.max(1);
        let exponent = value.ilog2();
        if exponent <= Self::FINE {
            return value as usize;
        }
        let shift = exponent - Self::FINE;
        // The first bit is always set, so each exponent has its own range.
        ((shift as usize) << Self::FINE) + (value >> shift) as usize
    }

    /// The middle of the values with an index.
    fn value(index: usize) -> u64 {
        let fine = 1 << Self::FINE;
        if index < 2 * fine {
            return index as u64;
        }
        let shift = index / fine - 1;
        let start = ((index - shift * fine) as u64) << shift;
        start + (1 << shift) / 2
    }

    fn add(&mut self, duration: Duration) {
        let nanoseconds = duration.as_nanos() as u64;
        self.counts[Self::index(nanoseconds)] += 1;
        self.total += 1;
        self.sum += u128::from(nanoseconds);
    }

    fn merge(&mut self, other: &Self) {
        for (to, from) in self.counts.iter_mut().zip(&other.counts) {
            *to += from;
        }
        self.total += other.total;
        self.sum += other.sum;
    }

    fn quantile(&self, part: f64) -> f64 {
        let wanted = (self.total as f64 * part) as u64;
        let mut seen = 0;
        for (index, count) in self.counts.iter().enumerate() {
            seen += count;
            if seen > wanted {
                return Self::value(index) as f64 / 1000.0;
            }
        }
        0.0
    }

    fn mean(&self) -> f64 {
        self.sum as f64 / self.total.max(1) as f64 / 1000.0
    }

    /// In microseconds.
    fn text(&self) -> String {
        let [p50, p99, p999] = [0.5, 0.99, 0.999].map(|part| self.quantile(part));
        let mean = self.mean();
        format!("mean_us={mean:.2} p50_us={p50:.2} p99_us={p99:.2} p999_us={p999:.2}")
    }
}

/// xorshift64.
struct Random(u64);

impl Random {
    /// Another sequence for each job and each measurement.
    fn new(job: usize) -> Self {
        let time = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let mut value = time.unwrap().as_nanos() as u64 ^ (job as u64) << 48;
        // The end of splitmix64, because similar values would begin similar sequences.
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        Self((value ^ (value >> 31)) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Aligned memory that is never freed.
fn memory(len: usize) -> *mut u8 {
    let layout = Layout::from_size_align(len, 4096).unwrap();
    // SAFETY: the length is not 0.
    let address = unsafe { alloc_zeroed(layout) };
    assert!(!address.is_null());
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    for word in 0..len / 8 {
        // SAFETY: this is in the memory from above, which nobody else has yet.
        unsafe { address.cast::<u64>().add(word).write(random.next()) };
    }
    address
}

#[derive(Clone, Copy)]
struct DiskLoad<'a> {
    path: &'a str,
    write: bool,
    random: bool,
    block: usize,
    depth: usize,
    jobs: usize,
    duration: Duration,
    asynchronous: bool,
}

/// `struct iocb` in `linux/aio_abi.h`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Iocb {
    data: u64,
    key: u32,
    flags: u32,
    opcode: u16,
    priority: i16,
    file: u32,
    buffer: u64,
    len: u64,
    offset: i64,
    reserved: u64,
    more_flags: u32,
    event: u32,
}

/// `struct io_event`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Event {
    data: u64,
    object: u64,
    result: i64,
    result2: i64,
}

fn check(result: i64, what: &str) -> i64 {
    assert!(result >= 0, "{what}: {}", io::Error::last_os_error());
    result
}

/// The next position of a job.
struct Positions {
    random: Option<Random>,
    first: u64,
    count: u64,
    next: u64,
}

impl Positions {
    /// A job with a sequential load has a part of the disk for itself.
    fn new(load: &DiskLoad<'_>, job: usize, size: u64) -> Self {
        let blocks = size / load.block as u64;
        if load.random {
            return Self {
                random: Some(Random::new(job)),
                first: 0,
                count: blocks,
                next: 0,
            };
        }
        let count = blocks / load.jobs as u64;
        Self {
            random: None,
            first: count * job as u64,
            count,
            next: 0,
        }
    }

    fn next(&mut self) -> u64 {
        match &mut self.random {
            Some(random) => random.next() % self.count,
            None => {
                self.next = (self.next + 1) % self.count;
                self.first + self.next
            }
        }
    }
}

/// The time that counts.
#[derive(Clone, Copy)]
struct Window {
    start: Instant,
    end: Instant,
}

impl Window {
    fn contains(&self, time: Instant) -> bool {
        (self.start..self.end).contains(&time)
    }
}

/// Keeps `depth` requests in the kernel. Returns the times of those that ended in the window, and
/// the time that the kernel needed to accept requests. If that is long, fewer than `depth` were
/// really in flight.
fn load_asynchronously(
    load: &DiskLoad<'_>,
    file: &File,
    depth: usize,
    mut positions: Positions,
    window: Window,
) -> (Histogram, Duration) {
    let mut histogram = Histogram::new();
    let mut submitting = Duration::ZERO;
    let mut context = 0u64;
    // SAFETY: the kernel only writes the context.
    let result = unsafe { libc::syscall(libc::SYS_io_setup, depth, &raw mut context) };
    check(result, "io_setup");
    let buffers = memory(depth * load.block) as u64;
    let opcode = u16::from(load.write);
    let mut requests: Vec<_> = (0..depth)
        .map(|index| Iocb {
            data: index as u64,
            opcode,
            file: file.as_raw_fd() as u32,
            buffer: buffers + (index * load.block) as u64,
            len: load.block as u64,
            ..Iocb::default()
        })
        .collect();
    let mut begun = vec![Instant::now(); depth];
    let mut ready: Vec<usize> = (0..depth).collect();
    let mut events = vec![Event::default(); depth];
    let mut in_flight = 0;
    while in_flight > 0 || !ready.is_empty() {
        let mut list: Vec<*mut Iocb> = Vec::with_capacity(ready.len());
        for &index in &ready {
            requests[index].offset = (positions.next() * load.block as u64) as i64;
            list.push(&raw mut requests[index]);
            begun[index] = Instant::now();
        }
        let begin = Instant::now();
        let mut rest = &mut list[..];
        while !rest.is_empty() {
            // SAFETY: the requests and their buffers exist until all of them have ended.
            let count = unsafe {
                libc::syscall(libc::SYS_io_submit, context, rest.len(), rest.as_mut_ptr())
            };
            rest = &mut rest[check(count, "io_submit") as usize..];
        }
        if window.contains(begin) {
            submitting += begin.elapsed();
        }
        in_flight += ready.len();
        ready.clear();
        // SAFETY: the kernel writes as many events as there is room for.
        let count = unsafe {
            libc::syscall(
                libc::SYS_io_getevents,
                context,
                1usize,
                depth,
                events.as_mut_ptr(),
                std::ptr::null::<libc::timespec>(),
            )
        };
        let now = Instant::now();
        let count = check(count, "io_getevents") as usize;
        in_flight -= count;
        for event in &events[..count] {
            assert_eq!(event.result, load.block as i64, "a request has failed");
            let index = event.data as usize;
            if window.contains(now) {
                histogram.add(now - begun[index]);
            }
            if now < window.end {
                ready.push(index);
            }
        }
    }
    // SAFETY: nothing is in flight.
    unsafe { libc::syscall(libc::SYS_io_destroy, context) };
    (histogram, submitting)
}

/// One request after another.
fn load_synchronously(
    load: &DiskLoad<'_>,
    file: &File,
    mut positions: Positions,
    window: Window,
) -> Histogram {
    let mut histogram = Histogram::new();
    let address = memory(load.block);
    // SAFETY: the memory has this length and belongs to this function.
    let buffer = unsafe { std::slice::from_raw_parts_mut(address, load.block) };
    loop {
        let begin = Instant::now();
        if begin >= window.end {
            return histogram;
        }
        let position = positions.next() * load.block as u64;
        if load.write {
            file.write_all_at(buffer, position).unwrap();
        } else {
            file.read_exact_at(buffer, position).unwrap();
        }
        let now = Instant::now();
        if window.contains(now) {
            histogram.add(now - begin);
        }
    }
}

/// What the kernel has counted for a disk: requests, bytes, and the sum of the times of all
/// requests in milliseconds.
fn kernel_counters(path: &str, write: bool) -> Option<[u64; 3]> {
    let name = path.strip_prefix("/dev/")?;
    let text = fs::read_to_string(format!("/sys/class/block/{name}/stat")).ok()?;
    let fields: Vec<u64> = text.split_whitespace().flat_map(str::parse).collect();
    let first = if write { 4 } else { 0 };
    Some([fields[first], fields[first + 2] * 512, fields[first + 3]])
}

struct DiskResult {
    histogram: Histogram,
    /// The part of the time that the threads needed to pass requests to the kernel.
    submitting: f64,
    seconds: f64,
    /// The difference of the counters of the kernel, and the time between.
    kernel: Option<([u64; 3], f64)>,
}

fn load_disk(mut load: DiskLoad<'_>) -> DiskResult {
    // Several disks at the same time: the jobs are divided among them.
    let paths: Vec<_> = load.path.split(',').collect();
    let files: Vec<_> = paths
        .iter()
        .map(|path| {
            let mut options = OpenOptions::new();
            options.read(true).write(load.write);
            let options = options.custom_flags(libc::O_DIRECT);
            options.open(path).unwrap_or_else(|e| panic!("{path}: {e}"))
        })
        .collect();
    let threads = if load.asynchronous {
        load.jobs
    } else {
        load.depth
    };
    load.jobs = threads;
    assert!(threads.is_multiple_of(files.len()) && load.depth.is_multiple_of(threads));
    let start = Instant::now() + WARM_UP;
    let window = Window {
        start,
        end: start + load.duration,
    };
    let sum = |values: Vec<Option<[u64; 3]>>| {
        let values: Option<Vec<_>> = values.into_iter().collect();
        Some(values?.iter().fold([0; 3], |mut sum, value| {
            sum.iter_mut()
                .zip(value)
                .for_each(|(sum, value)| *sum += value);
            sum
        }))
    };
    let counters = || {
        let values = paths.iter().map(|path| kernel_counters(path, load.write));
        (sum(values.collect()), Instant::now())
    };
    let mut histogram = Histogram::new();
    let mut submitting = Duration::ZERO;
    let kernel = thread::scope(|scope| {
        let jobs: Vec<_> = (0..threads)
            .map(|job| {
                let (load, file) = (&load, &files[job % files.len()]);
                scope.spawn(move || {
                    let size = {
                        use std::io::Seek;
                        let mut file = file;
                        file.seek(io::SeekFrom::End(0)).unwrap()
                    };
                    let positions = Positions::new(load, job, size);
                    match load.asynchronous {
                        true => {
                            let depth = load.depth / threads;
                            load_asynchronously(load, file, depth, positions, window)
                        }
                        false => {
                            let histogram = load_synchronously(load, file, positions, window);
                            (histogram, Duration::ZERO)
                        }
                    }
                })
            })
            .collect();
        thread::sleep(window.start.saturating_duration_since(Instant::now()));
        print("BEGIN");
        let before = counters();
        thread::sleep(window.end.saturating_duration_since(Instant::now()));
        let after = counters();
        print("END");
        for job in jobs {
            let (times, time) = job.join().unwrap();
            histogram.merge(&times);
            submitting += time;
        }
        let (Some(before), Some(after), time) = (before.0, after.0, after.1 - before.1) else {
            return None;
        };
        let difference = [0, 1, 2].map(|index| after[index] - before[index]);
        Some((difference, time.as_secs_f64()))
    });
    DiskResult {
        histogram,
        submitting: submitting.as_secs_f64() / load.duration.as_secs_f64() / threads as f64,
        seconds: load.duration.as_secs_f64(),
        kernel,
    }
}

/// One write, so that the messages of the kernel cannot be in the middle.
fn print(line: &str) {
    if IS_QUIET.get() {
        return;
    }
    let _ = io::stdout().write_all(format!("{line}\n").as_bytes());
}

/// Prints the line of a load that has ended.
fn print_result(arguments: &[&str], text: &str) {
    let load = arguments.join(" ");
    let beside = BESIDE.with_borrow(|beside| match beside {
        Some(other) => format!(" beside {other}"),
        None => String::new(),
    });
    print(&format!("RESULT {load}{beside} {text}"));
}

fn beside(arguments: &[&str]) {
    let middle = arguments.iter().position(|word| *word == "--");
    let (first, second) = arguments.split_at(middle.expect("two loads with -- between them"));
    thread::scope(|scope| {
        let other = scope.spawn(|| {
            IS_QUIET.set(true);
            run(first);
        });
        // It has begun to count by then.
        thread::sleep(WARM_UP * 2);
        BESIDE.set(Some(first.join(" ")));
        run(&second[1..]);
        BESIDE.set(None);
        assert!(!other.is_finished(), "the first load was too short");
        other.join().unwrap();
    });
}

fn disk(arguments: &[&str]) {
    let [
        path,
        direction,
        pattern,
        block,
        depth,
        jobs,
        seconds,
        engine,
    ] = arguments
    else {
        panic!("see the first lines of the source");
    };
    let load = DiskLoad {
        path,
        write: *direction == "write",
        random: *pattern == "random",
        block: block.parse().unwrap(),
        depth: depth.parse().unwrap(),
        jobs: jobs.parse().unwrap(),
        duration: Duration::from_secs_f64(seconds.parse().unwrap()),
        asynchronous: *engine == "aio",
    };
    let result = load_disk(load);
    let count = result.histogram.total;
    let rate = count as f64 / result.seconds;
    let megabytes = rate * load.block as f64 / 1e6;
    // The mean number of requests in flight, from the times of the requests (Little's law).
    let depth = rate * result.histogram.mean() / 1e6;
    let mut line = format!(
        "iops={rate:.0} mb_s={megabytes:.1} {} own_depth={depth:.2} submitting={:.3}",
        result.histogram.text(),
        result.submitting
    );
    if let Some(([requests, bytes, milliseconds], seconds)) = result.kernel {
        let depth = milliseconds as f64 / 1000.0 / seconds;
        line += &format!(
            " kernel_iops={:.0} kernel_mb_s={:.1} kernel_depth={depth:.2}",
            requests as f64 / seconds,
            bytes as f64 / 1e6 / seconds
        );
    }
    print_result(arguments, &line);
}

/// Tests this program with a file or a disk of at least 16 MiB, which it overwrites.
fn check_self(path: &str) {
    // The histogram, over all sizes.
    for shift in 0..60 {
        for value in [1u64 << shift, (1 << shift) * 5 / 4, (1 << shift) * 2 - 1] {
            let found = Histogram::value(Histogram::index(value));
            assert!(found.abs_diff(value) * 64 <= value, "{value}: {found}");
        }
    }
    let mut histogram = Histogram::new();
    (1..=1000).for_each(|value| histogram.add(Duration::from_micros(value)));
    for (part, expected) in [(0.5, 500.0), (0.99, 990.0)] {
        let value = histogram.quantile(part);
        assert!((value - expected).abs() < expected / 50.0, "{value}");
    }
    assert!((histogram.mean() - 500.5).abs() < 0.01);

    // The last load writes each block several times, always from the same buffer. So the positions
    // and the lengths are right if the file is full of it afterwards.
    let options = |write| {
        let mut options = OpenOptions::new();
        options.read(true).write(write);
        options
    };
    let file = options(true).open(path).unwrap();
    const SIZE: usize = 16 << 20;
    file.write_all_at(&vec![0; SIZE], 0).unwrap();
    file.sync_all().unwrap();
    for asynchronous in [true, false] {
        for (random, depth, jobs) in [(true, 1, 1), (true, 8, 2), (false, 32, 4)] {
            for write in [false, true] {
                let load = DiskLoad {
                    path,
                    write,
                    random,
                    block: 4096,
                    depth,
                    jobs,
                    duration: Duration::from_secs(1),
                    asynchronous,
                };
                let begin = Instant::now();
                let result = load_disk(load);
                let elapsed = begin.elapsed().as_secs_f64();
                assert!((1.5..2.5).contains(&elapsed), "{elapsed} seconds");
                let rate = result.histogram.total as f64 / result.seconds;
                let own = rate * result.histogram.mean() / 1e6;
                let limit = depth as f64;
                // Each request is one of `depth` all the time, except for the program itself.
                assert!(
                    (0.5 * limit..1.05 * limit).contains(&own),
                    "{own} of {depth}"
                );
                let Some(([requests, bytes, milliseconds], seconds)) = result.kernel else {
                    print(&format!(
                        "{own:.2} of {depth} in flight, {rate:.0} requests/s"
                    ));
                    continue;
                };
                let of_kernel = requests as f64 / seconds;
                assert!((of_kernel / rate - 1.0).abs() < 0.05, "{of_kernel} {rate}");
                assert_eq!(bytes, requests * 4096);
                let kernel_depth = milliseconds as f64 / 1000.0 / seconds;
                print(&format!(
                    "{own:.2} of {depth} in flight, kernel: {kernel_depth:.2}, \
                     {rate:.0} requests/s, kernel: {of_kernel:.0}"
                ));
            }
        }
    }
    // The last ones wrote all blocks one after another.
    let mut content = vec![0; SIZE];
    let file = options(false).open(path).unwrap();
    file.read_exact_at(&mut content, 0).unwrap();
    // SAFETY: the memory has this length, and nobody else has it.
    let expected = unsafe { std::slice::from_raw_parts(memory(4096), 4096) };
    for (index, block) in content.chunks(4096).enumerate() {
        assert!(block == expected, "block {index} has another content");
    }
    print("RESULT check ok");
}

/// Reads a line, one byte after another, so that nothing after it is lost.
fn read_line(mut stream: &TcpStream) -> io::Result<String> {
    let mut line = Vec::new();
    let mut byte = [0];
    loop {
        stream.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            return Ok(String::from_utf8(line).unwrap());
        }
        line.push(byte[0]);
    }
}

/// Takes everything until the end of the stream. Returns the bytes in the window, and its length.
fn receive(mut stream: &TcpStream, size: usize, duration: Duration) -> io::Result<(u64, f64)> {
    let mut buffer = vec![0; size.max(4096)];
    stream.read_exact(&mut buffer[..1])?;
    let start = Instant::now() + WARM_UP;
    let end = start + duration;
    let mut bytes = 0;
    loop {
        let count = stream.read(&mut buffer)?;
        let now = Instant::now();
        if count == 0 {
            break;
        }
        // The whole window counts, also if nothing arrives for a while.
        if (start..end).contains(&now) {
            bytes += count as u64;
        }
    }
    Ok((bytes, duration.as_secs_f64()))
}

fn send(mut stream: &TcpStream, size: usize, duration: Duration) -> io::Result<()> {
    let buffer = vec![0x5a; size];
    let end = Instant::now() + 2 * WARM_UP + duration;
    while Instant::now() < end {
        stream.write_all(&buffer)?;
    }
    stream.shutdown(Shutdown::Write)
}

/// The datagrams that this side has received and dropped, because the program was too slow.
fn dropped_datagrams() -> u64 {
    let text = fs::read_to_string("/proc/net/snmp").unwrap();
    let mut lines = text.lines().filter(|line| line.starts_with("Udp:"));
    let [names, values] = [(); 2].map(|()| lines.next().unwrap().split(' '));
    let mut found = names
        .zip(values)
        .filter(|(name, _)| *name == "RcvbufErrors");
    found.next().unwrap().1.parse().unwrap()
}

/// Counts datagrams until `ended` returns true.
fn receive_datagrams(
    socket: &UdpSocket,
    size: usize,
    duration: Duration,
    ended: impl Fn() -> bool,
) -> io::Result<(u64, f64)> {
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    let mut buffer = vec![0; size];
    let mut window: Option<Window> = None;
    let mut count = 0;
    loop {
        match socket.recv(&mut buffer) {
            Ok(_) => {
                let now = Instant::now();
                let window = window.get_or_insert(Window {
                    start: now + WARM_UP,
                    end: now + WARM_UP + duration,
                });
                count += u64::from(window.contains(now));
            }
            Err(_) if ended() => return Ok((count, duration.as_secs_f64())),
            Err(_) => {}
        }
    }
}

/// Returns the number of datagrams that the socket has accepted. The kernel can still drop them
/// before the interface without telling.
fn send_datagrams(socket: &UdpSocket, size: usize, duration: Duration) -> u64 {
    let buffer = vec![0x5a; size];
    let end = Instant::now() + 2 * WARM_UP + duration;
    let mut count = 0;
    while Instant::now() < end {
        count += u64::from(socket.send(&buffer).is_ok());
    }
    count
}

/// Whether the other side has said something or has closed its direction.
fn has_ended(stream: &TcpStream) -> bool {
    stream.set_nonblocking(true).unwrap();
    let result = stream.peek(&mut [0]);
    stream.set_nonblocking(false).unwrap();
    result.is_ok()
}

fn serve_one(mut stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let line = read_line(stream)?;
    let words: Vec<_> = line.split(' ').collect();
    let [kind, size, seconds, port] = words[..] else {
        return Err(io::Error::other(line));
    };
    let size: usize = size.parse().unwrap();
    let duration = Duration::from_secs_f64(seconds.parse().unwrap());
    match kind {
        "tcp-up" => {
            let (bytes, seconds) = receive(stream, size, duration)?;
            writeln!(stream, "{bytes} {seconds} 0")
        }
        "tcp-down" => send(stream, size, duration),
        "udp-up" => {
            let mut address = stream.local_addr()?;
            address.set_port(0);
            let socket = UdpSocket::bind(address)?;
            writeln!(stream, "{}", socket.local_addr()?.port())?;
            let dropped = dropped_datagrams();
            let (count, seconds) =
                receive_datagrams(&socket, size, duration, || has_ended(stream))?;
            let dropped = dropped_datagrams() - dropped;
            writeln!(stream, "{count} {seconds} {dropped}")
        }
        "udp-down" => {
            let mut address = stream.local_addr()?;
            address.set_port(0);
            let socket = UdpSocket::bind(address)?;
            let mut peer = stream.peer_addr()?;
            peer.set_port(port.parse().unwrap());
            socket.connect(peer)?;
            let sent = send_datagrams(&socket, size, duration);
            writeln!(stream, "{sent}")
        }
        "rtt" => {
            let mut buffer = vec![0; size];
            while stream.read_exact(&mut buffer).is_ok() {
                stream.write_all(&buffer)?;
            }
            Ok(())
        }
        _ => Err(io::Error::other(line)),
    }
}

fn serve(address: &str) {
    let listener = TcpListener::bind(address).unwrap();
    print("SERVING");
    for stream in listener.incoming() {
        let stream = stream.unwrap();
        thread::spawn(move || {
            if let Err(e) = serve_one(&stream) {
                eprintln!("connection: {e}");
            }
        });
    }
}

/// What a stream has found: a number of bytes or datagrams, the seconds, the times, and how many
/// datagrams were sent, and dropped by the receiver.
type NetResult = (u64, f64, Histogram, [u64; 2]);

fn run_stream(
    address: &str,
    kind: &str,
    size: usize,
    duration: Duration,
    all: &Barrier,
) -> io::Result<NetResult> {
    let stream = TcpStream::connect(address);
    // Also after an error, because the others wait for all.
    all.wait();
    let mut stream = &stream?;
    stream.set_nodelay(true)?;
    let mut local = stream.local_addr()?;
    local.set_port(0);
    let socket = UdpSocket::bind(local)?;
    let port = socket.local_addr()?.port();
    writeln!(stream, "{kind} {size} {} {port}", duration.as_secs_f64())?;
    let mut histogram = Histogram::new();
    let answer = |line: String| {
        let words: Vec<_> = line.split(' ').collect();
        let count = words[0].parse().unwrap();
        (
            (count, words[1].parse().unwrap()),
            words[2].parse().unwrap(),
        )
    };
    let ((count, seconds), datagrams) = match kind {
        "tcp-up" => {
            send(stream, size, duration)?;
            (answer(read_line(stream)?).0, [0, 0])
        }
        "tcp-down" => (receive(stream, size, duration)?, [0, 0]),
        "udp-up" => {
            let mut server = stream.peer_addr()?;
            server.set_port(read_line(stream)?.parse().unwrap());
            socket.connect(server)?;
            let sent = send_datagrams(&socket, size, duration);
            stream.shutdown(Shutdown::Write)?;
            let (result, dropped) = answer(read_line(stream)?);
            (result, [sent, dropped])
        }
        "udp-down" => {
            let dropped = dropped_datagrams();
            let result = receive_datagrams(&socket, size, duration, || has_ended(stream))?;
            let dropped = dropped_datagrams() - dropped;
            (result, [read_line(stream)?.parse().unwrap(), dropped])
        }
        "rtt" => {
            let mut buffer = vec![0x5a; size];
            let start = Instant::now() + WARM_UP;
            let window = Window {
                start,
                end: start + duration,
            };
            loop {
                let begin = Instant::now();
                stream.write_all(&buffer)?;
                stream.read_exact(&mut buffer)?;
                let now = Instant::now();
                if window.contains(now) {
                    histogram.add(now - begin);
                }
                if now >= window.end {
                    break ((histogram.total, duration.as_secs_f64()), [0, 0]);
                }
            }
        }
        _ => panic!("{kind}"),
    };
    Ok((count, seconds, histogram, datagrams))
}

/// The network interfaces of the guest, except for the loopback one.
fn interfaces() -> impl Iterator<Item = String> {
    ["eth0", "eth1"]
        .into_iter()
        .filter(|name| fs::exists(format!("/sys/class/net/{name}")).unwrap())
        .map(str::to_owned)
}

/// The bytes and frames that the interfaces of the guest have received and sent.
fn interface_counters() -> Option<[u64; 4]> {
    // On the host, this name can be that of any interface.
    if std::process::id() != 1 {
        return None;
    }
    let mut values = [0; 4];
    let names = ["rx_bytes", "rx_packets", "tx_bytes", "tx_packets"];
    for interface in interfaces() {
        for (value, name) in values.iter_mut().zip(names) {
            let path = format!("/sys/class/net/{interface}/statistics/{name}");
            let count: u64 = fs::read_to_string(path).ok()?.trim().parse().ok()?;
            *value += count;
        }
    }
    Some(values)
}

fn net(arguments: &[&str]) {
    let [address, kind, size, streams, seconds] = arguments else {
        panic!("see the first lines of the source");
    };
    let size: usize = size.parse().unwrap();
    let streams: usize = streams.parse().unwrap();
    let addresses: Vec<_> = address.split(',').collect();
    let duration = Duration::from_secs_f64(seconds.parse().unwrap());
    let barrier = Barrier::new(streams + 1);
    let results: Vec<_> = thread::scope(|scope| {
        let barrier = &barrier;
        let threads: Vec<_> = (0..streams)
            .map(|stream| addresses[stream % addresses.len()])
            .map(|address| scope.spawn(move || run_stream(address, kind, size, duration, barrier)))
            .collect();
        barrier.wait();
        thread::sleep(WARM_UP);
        print("BEGIN");
        let before = interface_counters();
        let begin = Instant::now();
        thread::sleep(duration);
        let after = interface_counters();
        let seconds = begin.elapsed().as_secs_f64();
        print("END");
        if let (Some(before), Some(after)) = (before, after) {
            let rate = |index: usize| (after[index] - before[index]) as f64 / seconds;
            print(&format!(
                "INTERFACE rx_mbit_s={:.1} rx_frames_s={:.0} tx_mbit_s={:.1} tx_frames_s={:.0}",
                rate(0) * 8.0 / 1e6,
                rate(1),
                rate(2) * 8.0 / 1e6,
                rate(3)
            ));
        }
        threads
            .into_iter()
            .map(|t| t.join().unwrap().unwrap())
            .collect()
    });
    let mut histogram = Histogram::new();
    let (mut rate, mut sent, mut dropped) = (0.0, 0, 0);
    for (count, seconds, times, datagrams) in &results {
        rate += *count as f64 / seconds;
        sent += datagrams[0];
        dropped += datagrams[1];
        histogram.merge(times);
    }
    let line = match *kind {
        "tcp-up" | "tcp-down" => format!("mbit_s={:.1}", rate * 8.0 / 1e6),
        "rtt" => format!("rate={rate:.0} {}", histogram.text()),
        _ => {
            let all = (duration + 2 * WARM_UP).as_secs_f64();
            let [sent, dropped] = [sent, dropped].map(|count| count as f64 / all);
            format!("datagrams_s={rate:.0} sent_s={sent:.0} dropped_by_receiver_s={dropped:.0}")
        }
    };
    print_result(arguments, &line);
}

fn mount(kind: &str, place: &str) {
    let _ = fs::create_dir(place);
    let [kind, place] = [kind, place].map(|text| CString::new(text).unwrap());
    // SAFETY: the strings end with a zero.
    let result = unsafe {
        libc::mount(
            kind.as_ptr(),
            place.as_ptr(),
            kind.as_ptr(),
            0,
            std::ptr::null(),
        )
    };
    // The kernel can have mounted /dev already.
    if result != 0 {
        eprintln!("mount: {}", io::Error::last_os_error());
    }
}

/// Gives the interfaces the addresses 10.0.0.2/24 and 10.0.1.2/24, and starts them.
fn set_up_network() {
    let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
    let request = |name: &str| {
        // SAFETY: all bytes of this structure can be zero.
        let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
        for (to, from) in request.ifr_name.iter_mut().zip(name.bytes()) {
            *to = from as libc::c_char;
        }
        request
    };
    let call = |file: RawFd, number, request: &libc::ifreq| {
        // SAFETY: the kernel only reads the structure.
        let result = unsafe { libc::ioctl(file, number, &raw const *request) };
        check(result.into(), "network");
    };
    let up = |name: &str| {
        let mut request = request(name);
        request.ifr_ifru.ifru_flags = libc::IFF_UP as libc::c_short;
        call(socket.as_raw_fd(), libc::SIOCSIFFLAGS, &request);
    };
    up("lo");
    for name in interfaces() {
        // The order of the names is not the one of the arguments. The last byte of the first
        // interface is 3.
        let mac = fs::read_to_string(format!("/sys/class/net/{name}/address")).unwrap();
        let network = u8::from(!mac.trim().ends_with("03"));
        for (number, address) in [
            (libc::SIOCSIFADDR, [10, 0, network, 2]),
            (libc::SIOCSIFNETMASK, [255, 255, 255, 0]),
        ] {
            let mut request = request(&name);
            let address = libc::sockaddr_in {
                sin_family: libc::AF_INET as libc::sa_family_t,
                sin_port: 0,
                sin_addr: libc::in_addr {
                    s_addr: u32::from_ne_bytes(address),
                },
                sin_zero: [0; 8],
            };
            // SAFETY: an address of this kind fits.
            unsafe {
                (&raw mut request.ifr_ifru)
                    .cast::<libc::sockaddr_in>()
                    .write(address)
            };
            call(socket.as_raw_fd(), number, &request);
        }
        up(&name);
    }
}

/// The first process of a guest.
fn init() {
    mount("devtmpfs", "/dev");
    mount("proc", "/proc");
    mount("sysfs", "/sys");
    // The host has a scheduler of its own.
    for disk in fs::read_dir("/sys/block").unwrap().flatten() {
        let path = disk.path().join("queue/scheduler");
        if disk.file_name().to_string_lossy().starts_with("vd") {
            fs::write(path, "none").unwrap();
        }
    }
    set_up_network();
    print("READY");
    for line in BufReader::new(File::open("/plan").unwrap()).lines() {
        let line = line.unwrap();
        // A panic ends only this line.
        let result = thread::spawn(move || run(&line.split(' ').collect::<Vec<_>>())).join();
        if result.is_err() {
            print("RESULT failed");
        }
        thread::sleep(Duration::from_millis(300));
    }
    print("DONE");
    // SAFETY: nothing is lost, because the disks have no file system.
    unsafe { libc::reboot(libc::RB_POWER_OFF) };
}

fn run(arguments: &[&str]) {
    match arguments {
        ["disk", rest @ ..] => disk(rest),
        ["beside", rest @ ..] => beside(rest),
        ["check", path] => check_self(path),
        ["serve", address] => serve(address),
        ["net", rest @ ..] => net(rest),
        _ => panic!("see the first lines of the source"),
    }
}

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    if std::process::id() == 1 {
        init();
        return;
    }
    run(&arguments.iter().map(String::as_str).collect::<Vec<_>>());
}
