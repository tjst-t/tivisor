//! Requests of a guest for variables, right and wrong ones. The offsets are those of the tables in
//! 07-variable-interface.md (3), and not constants of the product.

pub const VARIABLES: [u8; 16] = [
    0x33, 0xd5, 0x32, 0xed, 0xe6, 0x99, 0x09, 0x42, 0x9c, 0xc0, 0x2d, 0x72, 0xcd, 0xd9, 0x98, 0xa7,
];
pub const POLICIES: [u8; 16] = [
    0x11, 0x0d, 0x1b, 0xda, 0xa7, 0xd1, 0xc4, 0x46, 0x9d, 0xc9, 0xf3, 0x71, 0x48, 0x75, 0xc6, 0xeb,
];

pub fn outer(guid: [u8; 16], content: &[u8]) -> Vec<u8> {
    [&guid[..], &(content.len() as u64).to_le_bytes(), content].concat()
}

/// A request for variables, with a result that nobody sends.
pub fn request(function: u64, body: &[u8]) -> Vec<u8> {
    let header = [function.to_le_bytes(), [0xee; 8]].concat();
    outer(VARIABLES, &[&header, body].concat())
}

/// A name with its zero.
pub fn text(name: &str) -> Vec<u8> {
    let units = name.encode_utf16().chain([0]);
    units.flat_map(u16::to_le_bytes).collect()
}

/// The body of functions 1 and 3. The lengths can be wrong.
pub fn access(value_len: u64, name_len: u64, attributes: u32, rest: &[u8]) -> Vec<u8> {
    let mut body = VENDOR.to_vec();
    body.extend(value_len.to_le_bytes());
    body.extend(name_len.to_le_bytes());
    body.extend(attributes.to_le_bytes());
    body.extend(rest);
    body
}

pub fn set(name: &str, attributes: u32, value: &[u8]) -> Vec<u8> {
    let name = text(name);
    let rest = [&name, value].concat();
    request(
        3,
        &access(value.len() as u64, name.len() as u64, attributes, &rest),
    )
}

pub fn get(name: &str, room: usize) -> Vec<u8> {
    let name = text(name);
    let rest = [&name[..], &vec![0xcc; room]].concat();
    request(1, &access(room as u64, name.len() as u64, 0, &rest))
}

pub fn next(guid: [u8; 16], room: u64, name: &[u8]) -> Vec<u8> {
    request(2, &[&guid[..], &room.to_le_bytes(), name].concat())
}

pub fn lock(name_len: u64, name: &[u8]) -> Vec<u8> {
    request(8, &[&VENDOR[..], &name_len.to_le_bytes(), name].concat())
}

pub fn policy(signature: &[u8; 4], version: u32, command: u32, rest: &[u8]) -> Vec<u8> {
    let mut content = signature.to_vec();
    content.extend(version.to_le_bytes());
    content.extend(command.to_le_bytes());
    content.extend([0xee; 8]);
    content.extend(rest);
    outer(POLICIES, &content)
}

/// An entry for command 3, from the numbers of its fixed part.
#[derive(Clone)]
pub struct Entry {
    pub version: u32,
    pub size: Option<u16>,
    pub name_at: Option<u16>,
    pub min: u32,
    pub max: u32,
    pub required: u32,
    pub forbidden: u32,
    pub lock: u8,
    pub state: Vec<u8>,
    pub name: Vec<u8>,
}

pub fn entry() -> Entry {
    Entry {
        version: 0x10000,
        size: None,
        name_at: None,
        min: 0,
        max: 0,
        required: 0,
        forbidden: 0,
        lock: 0,
        state: Vec::new(),
        name: text("Name"),
    }
}

impl Entry {
    pub fn bytes(&self) -> Vec<u8> {
        let name_at = 44 + self.state.len() as u16;
        let size = name_at + self.name.len() as u16;
        let mut out = self.version.to_le_bytes().to_vec();
        out.extend(self.size.unwrap_or(size).to_le_bytes());
        out.extend(self.name_at.unwrap_or(name_at).to_le_bytes());
        out.extend(VENDOR);
        for number in [self.min, self.max, self.required, self.forbidden] {
            out.extend(number.to_le_bytes());
        }
        // Nobody looks at the last three.
        out.extend([self.lock, 0xaa, 0xbb, 0xcc]);
        out.extend(&self.state);
        out.extend(&self.name);
        out
    }

    pub fn add(&self) -> Vec<u8> {
        policy(b"VCPC", 1, 3, &self.bytes())
    }
}

pub fn long(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

pub const fn error(number: u64) -> u64 {
    1 << 63 | number
}

/// Small generator of numbers that are the same each time.
pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }

    pub fn one<T: Clone>(&mut self, all: &[T]) -> T {
        all[self.below(all.len())].clone()
    }
}

pub const VENDOR: [u8; 16] = [0x42; 16];

/// Requests that are nearly right, and requests that are not at all.
pub fn random_request(random: &mut Random) -> Vec<u8> {
    let names = [
        "a",
        "b",
        "Boot0000",
        "BootOrder",
        "A#",
        "SetupMode",
        "PK",
        "long name",
    ];
    let name = random.one(&names);
    let attributes = random.one(&[7, 7, 3, 6, 2, 0x47, 0x43, 0x27, 0]);
    let len = random.one(&[0, 1, 2, 7, 200, 3000]);
    let value: Vec<u8> = (0..len).map(|_| random.next() as u8).collect();
    let mut request = match random.below(8) {
        0 | 1 => set(name, attributes, &value),
        2 => get(name, len),
        3 => {
            let mut name = text(name);
            name.resize(name.len() + len, 0);
            next(random.one(&[VENDOR, [0; 16]]), name.len() as u64, &name)
        }
        4 => request(4, &[&[0; 24][..], &attributes.to_le_bytes()].concat()),
        5 => lock(text(name).len() as u64, &text(name)),
        6 => {
            let entry = Entry {
                min: random.below(3) as u32,
                max: random.below(5) as u32,
                required: random.below(4) as u32,
                forbidden: random.one(&[0, 0, 4, 8]),
                lock: random.below(4) as u8,
                state: random.one(&[Vec::new(), [&VENDOR[..], &[1, 0], &text("a")].concat()]),
                name: text(name),
                ..entry()
            };
            entry.add()
        }
        _ => policy(b"VCPC", 1, random.below(8) as u32, &value),
    };
    // Any number in it can be anything.
    for _ in 0..random.one(&[0, 0, 1, 1, 3]) {
        let at = 24 + random.below(request.len() - 24);
        let value = random.one(&[0, 0xff, 0x80, 1, random.0 as u8]);
        request[at] = value;
    }
    if random.below(4) == 0 {
        let len = 24 + 20 + random.below(request.len() - 24 - 19);
        request.truncate(len);
        let len = (len as u64 - 24).to_le_bytes();
        request[16..24].copy_from_slice(&len);
    }
    // The device sends these in another way.
    if request[..16] == VARIABLES && [5, 6].contains(&long(&request, 24)) {
        request[24] = 1;
    }
    request
}
