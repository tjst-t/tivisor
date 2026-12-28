//! The connection for the UEFI variables gets packets with random mistakes. Neither side may panic,
//! wait without an end, or allocate memory because of a number that it has only been told (D-60).
//!
//! The usual test is short. The long one is ignored, and these variables choose how long it is and
//! which mistakes it makes:
//!
//! ```text
//! TIVISOR_MUTATIONS=1000000 TIVISOR_MUTATION_SEED=1 \
//!     cargo test --release -p tivisor-common --test variables -- --ignored --nocapture
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::thread;
use std::time::{Duration, Instant};

use tivisor_common::variables::{
    Client, Fault, GuestRequest, Hello, Image, Phase, Recorded, Reply, Request, Saved, Server,
    Timeouts,
};

#[path = "common/variable_peer.rs"]
#[allow(dead_code, reason = "another test uses the rest")]
mod variable_peer;
use variable_peer::{Raw, Usual, generation, pair};

/// Counts what each thread has allocated.
struct Counting;

thread_local! {
    static NOW: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

fn count(change: isize) {
    // A thread that ends can free something after its counters are gone.
    let _ = NOW.try_with(|now| {
        now.set(now.get() + change);
        PEAK.with(|most| most.set(most.get().max(now.get())));
    });
}

// SAFETY: the system does everything. The counters allocate nothing.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        // SAFETY: the caller fulfils the same conditions.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
        count(-(layout.size() as isize));
        // SAFETY: as above.
        unsafe { System.dealloc(memory, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The most memory that this function needs, besides what there was before.
fn most_memory<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let before = NOW.get();
    PEAK.set(before);
    let result = f();
    (result, (PEAK.get() - before).cast_unsigned())
}

struct Random(u64);

impl Random {
    /// SplitMix64.
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = self.0;
        x = (x ^ x >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ x >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^ x >> 31
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }

    /// Numbers near the limits are more interesting than others.
    fn number(&mut self) -> u32 {
        const SOME: [u32; 12] = [
            0,
            1,
            23,
            24,
            4096,
            32768,
            65536,
            1 << 20,
            i32::MAX as u32,
            1 << 31,
            u32::MAX - 1,
            u32::MAX,
        ];
        match self.below(3) {
            0 => self.next() as u32,
            1 => SOME[self.below(SOME.len())]
                .wrapping_add(self.below(3) as u32)
                .wrapping_sub(1),
            _ => SOME[self.below(SOME.len())],
        }
    }
}

/// Makes one to three mistakes. The packets can stay as they were.
fn mutate(packets: &mut Vec<Vec<u8>>, random: &mut Random) {
    for _ in 0..1 + random.below(3) {
        if packets.is_empty() {
            return;
        }
        let i = random.below(packets.len());
        match random.below(8) {
            0 => {
                packets.remove(i);
            }
            1 => packets.insert(i, packets[i].clone()),
            2 => {
                let j = random.below(packets.len());
                packets.swap(i, j);
            }
            3 => {
                let len = random.below(packets[i].len() + 1);
                packets[i].truncate(len);
            }
            4 => {
                let more = random.below(40);
                packets[i].extend((0..more).map(|n| n as u8));
            }
            // A number in the header.
            5 if packets[i].len() >= 24 => {
                let at = 4 * random.below(6);
                let number = random.number();
                packets[i][at..at + 4].copy_from_slice(&number.to_le_bytes());
            }
            // One in the content, where the counts of the lists are.
            6 if packets[i].len() >= 28 => {
                let last = packets[i].len() - 4;
                let at = 24 + random.below((last - 23).min(200));
                let number = random.number();
                packets[i][at..at + 4].copy_from_slice(&number.to_le_bytes());
            }
            _ if !packets[i].is_empty() => {
                let at = random.below(packets[i].len().min(200));
                packets[i][at] ^= 1 << random.below(8);
            }
            _ => {}
        }
    }
}

fn requests() -> Vec<Request> {
    let recorded = Recorded {
        owner: 1,
        generation: Some(generation(1)),
    };
    let saved = Saved {
        generation: generation(1),
        phase: Phase::EndOfDxe,
        state: vec![1; 40_000],
    };
    vec![
        Request::Hello(Hello::new(Image::Variables)),
        Request::Open(recorded),
        Request::Load(saved),
        Request::Prepare { creates: true },
        Request::Activate(generation(2)),
        Request::Guest(GuestRequest::new(vec![1; 24]).unwrap()),
        Request::Phase(Phase::Runtime),
        Request::Guest(GuestRequest::new(vec![2; 65536]).unwrap()),
        Request::Save,
        Request::Reset,
        Request::Finish,
    ]
}

/// No side needs longer, also on a busy host. It is shorter than all limits of the product, so a wait
/// for one of those is a mistake too.
const LONG: Duration = Duration::from_secs(4);
/// The longest message, once as bytes and once as a value, and the rest.
const MOST: usize = (2 << 20) + (200 << 10);
/// Without such a message.
const FEW: usize = 400 << 10;

/// What both sides send if everything is right.
struct Traffic {
    /// For each request, the packets of the VMM and those of the other process.
    all: Vec<[Vec<Vec<u8>>; 2]>,
}

impl Traffic {
    fn record() -> Self {
        let (vmm, vmm_raw) = pair();
        let (service, service_raw) = pair();
        let [vmm_raw, service_raw] = [vmm_raw, service_raw].map(Raw::new);
        let requests = requests();
        let count = requests.len();
        let thread = thread::spawn(move || serve(service));
        let vmm = thread::spawn(move || {
            let mut client = Client::new(vmm, Timeouts::USUAL).unwrap();
            for request in requests {
                client.call(request, None).unwrap();
            }
        });
        // This is between them.
        let forward = |from: &Raw, to: &Raw| {
            let mut packets = Vec::new();
            loop {
                let packet = from.receive().unwrap();
                to.send(&packet).unwrap();
                let u32_at = |at: usize| u32::from_le_bytes(packet[at..at + 4].try_into().unwrap());
                let is_last = u32_at(16) + u32_at(20) == u32_at(4);
                let is_saving = packet[..2] == [1, 0xc0];
                packets.push(packet);
                if is_last && !is_saving {
                    return packets;
                }
            }
        };
        let all = (0..count)
            .map(|_| {
                [
                    forward(&vmm_raw, &service_raw),
                    forward(&service_raw, &vmm_raw),
                ]
            })
            .collect();
        vmm.join().unwrap();
        drop(service_raw);
        assert_eq!(thread.join().unwrap(), (count - 1, Fault::Closed));
        Self { all }
    }
}

/// Returns the number of requests after `Hello`, and why it has ended.
fn serve(socket: std::os::fd::OwnedFd) -> (usize, Fault) {
    let mut server = Server::new(socket, true).unwrap();
    let mut count = 0;
    let mut usual = Usual::default();
    let mut run = || -> Result<(), Fault> {
        server.greet()?;
        loop {
            let request = server.receive_request()?;
            count += 1;
            if let Request::Guest(_) = request {
                server.saving(false)?;
            }
            server.reply(usual.answer(&request))?;
        }
    };
    let fault = run().unwrap_err();
    (count, fault)
}

/// How often a side has worked until the end, and how often there was a fault.
#[derive(Debug, Default)]
struct Results {
    finished: usize,
    faults: usize,
}

/// The requests until the number `at` are right, and that one is not.
fn attack_service(traffic: &Traffic, random: &mut Random, results: &mut Results) {
    let at = random.below(traffic.all.len());
    let (ours, theirs) = pair();
    let raw = Raw::new(ours);
    let thread = thread::spawn(move || {
        let start = Instant::now();
        let (result, memory) = most_memory(|| serve(theirs));
        (result, memory, start.elapsed())
    });
    for [requests, replies] in &traffic.all[..at] {
        for packet in requests {
            raw.send(packet).unwrap();
        }
        for _ in replies {
            raw.receive().unwrap();
        }
    }
    let mut packets = traffic.all[at][0].clone();
    mutate(&mut packets, random);
    for packet in &packets {
        // It can have closed the connection.
        let _ = raw.send(packet);
    }
    drop(raw);
    let ((_, fault), memory, time) = thread.join().expect("a panic");
    let limit = if at == 2 || at == 8 { MOST } else { FEW };
    // The request before can be the long one.
    let limit = if at > 2 { MOST } else { limit };
    assert!(memory < limit, "{memory} bytes for request {at}: {fault}");
    assert!(time < LONG, "{time:?} for request {at}: {fault}");
    results.finished += usize::from(fault == Fault::Closed);
    results.faults += usize::from(fault != Fault::Closed);
}

/// The same with the replies.
fn attack_vmm(traffic: &Traffic, random: &mut Random, results: &mut Results) {
    let at = random.below(traffic.all.len());
    let (ours, theirs) = pair();
    let mut client = Client::new(ours, Timeouts::USUAL).unwrap();
    let raw = Raw::new(theirs);
    let mut packets = traffic.all[at][1].clone();
    mutate(&mut packets, random);
    let counts: Vec<_> = traffic.all[..=at]
        .iter()
        .map(|[all, _]| all.len())
        .collect();
    let right: Vec<_> = traffic.all[..at]
        .iter()
        .map(|[_, all]| all.clone())
        .collect();
    let thread = thread::spawn(move || {
        for (count, replies) in counts.into_iter().zip(right.into_iter().chain([packets])) {
            for _ in 0..count {
                if raw.receive().is_none() {
                    return;
                }
            }
            for packet in replies {
                let _ = raw.send(&packet);
            }
        }
    });
    let mut requests = requests();
    requests.truncate(at + 1);
    let last = requests.pop().unwrap();
    for request in requests {
        client.call(request, None).unwrap();
    }
    let start = Instant::now();
    let (result, memory) = most_memory(|| client.call(last, None));
    let time = start.elapsed();
    let limit = if at == 2 || at == 8 { MOST } else { FEW };
    assert!(memory < limit, "{memory} bytes for reply {at}: {result:?}");
    assert!(time < LONG, "{time:?} for reply {at}: {result:?}");
    match result {
        Ok(Reply::Guest(bytes)) => {
            assert!([24, 65536].contains(&bytes.len()), "another length");
            results.finished += 1;
        }
        Ok(_) => results.finished += 1,
        Err(_) => {
            results.faults += 1;
            assert_eq!(client.descriptor(), None);
        }
    }
    drop(client);
    thread.join().unwrap();
}

fn attack(times: usize, seed: u64) {
    println!("{times} mutations for each side, TIVISOR_MUTATION_SEED={seed}");
    let traffic = Traffic::record();
    let mut random = Random(seed);
    let mut results: [Results; 2] = Default::default();
    for number in 0..times {
        // Each has a seed of its own, which is enough to see it again.
        let seed = random.next();
        let run = |results: &mut [Results; 2]| {
            attack_service(&traffic, &mut Random(seed), &mut results[0]);
            attack_vmm(&traffic, &mut Random(seed), &mut results[1]);
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&mut results)));
        assert!(result.is_ok(), "mutation {number} has failed");
    }
    println!("the process with the variables and the VMM: {results:?}");
    // Both happen often, or this tests nothing.
    for Results { finished, faults } in results {
        assert!(finished > times / 50 && faults > times / 5);
    }
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| value.parse().unwrap())
}

fn seed() -> u64 {
    let time = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos() as u64;
    setting("TIVISOR_MUTATION_SEED", time % 1_000_000_007)
}

#[test]
fn random_mistakes_do_no_harm() {
    attack(500, seed());
}

#[test]
#[ignore = "takes minutes"]
fn random_mistakes_do_no_harm_long() {
    attack(setting("TIVISOR_MUTATIONS", 200_000) as usize, seed());
}
