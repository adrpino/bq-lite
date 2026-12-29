//! `Fingerprint2011`, the hash of the values in a sketch.

const K0: u64 = 0xa5b8_5c5e_198e_d849;
const K1: u64 = 0x8d58_ac26_afe1_2e47;
const K2: u64 = 0xc47b_6e9e_3a97_0ed3;
const K3: u64 = 0xc6a4_a793_5bd1_e995;

/// Up to 8 bytes from `at` on, little endian. Missing bytes are 0.
fn load(bytes: &[u8], at: usize) -> u64 {
    let mut word = [0; 8];
    let tail = bytes.get(at..).unwrap_or_default();
    for (slot, byte) in word.iter_mut().zip(tail) {
        *slot = *byte;
    }
    u64::from_le_bytes(word)
}

const fn mul(a: u64, b: u64) -> u64 {
    a.wrapping_mul(b)
}

const fn add(a: u64, b: u64) -> u64 {
    a.wrapping_add(b)
}

const fn shift_mix(value: u64) -> u64 {
    value ^ (value >> 47)
}

const fn mix_pair(high: u64, low: u64) -> u64 {
    let a = shift_mix(mul(low ^ high, K3));
    mul(shift_mix(mul(high ^ a, K3)), K3)
}

fn up_to_32(bytes: &[u8], len: u64) -> u64 {
    let mut hash = K0 ^ K1 ^ K2 ^ mul(len, K3);
    for chunk in bytes.chunks(8) {
        let word = load(chunk, 0);
        let data = if chunk.len() == 8 {
            mul(shift_mix(mul(word, K3)), K3)
        } else {
            word
        };
        hash = mul(hash ^ data, K3);
    }
    shift_mix(mul(shift_mix(hash), K3))
}

/// Mixes four words into two.
const fn mix_words(a_in: u64, z: u64, second: u64, third: u64) -> (u64, u64) {
    let b = add(a_in, z).rotate_right(52);
    let mut c = a_in.rotate_right(37);
    let mut a = add(a_in, second);
    c = add(c, a.rotate_right(7));
    a = add(a, third);
    (add(a, z), add(add(b, a.rotate_right(31)), c))
}

fn up_to_64(bytes: &[u8], len: u64) -> u64 {
    let end = |back: usize| load(bytes, bytes.len() - back);
    let first = add(load(bytes, 0), mul(add(len, end(16)), K0));
    let (vf, vs) = mix_words(first, load(bytes, 24), load(bytes, 8), load(bytes, 16));
    let (wf, ws) = mix_words(add(load(bytes, 16), end(32)), end(8), end(24), end(16));
    let r = shift_mix(add(mul(add(vf, ws), K2), mul(add(wf, vs), K0)));
    mul(shift_mix(add(mul(r, K0), vs)), K2)
}

fn weak_32(bytes: &[u8], at: usize, seed_a: u64, seed_b: u64) -> (u64, u64) {
    let last = load(bytes, at + 24);
    let c = add(seed_a, load(bytes, at));
    let b = add(add(seed_b, c), last).rotate_right(51);
    let a = add(add(c, load(bytes, at + 8)), load(bytes, at + 16));
    (add(a, last), add(add(b, a.rotate_right(23)), c))
}

fn long(bytes: &[u8], len: u64) -> u64 {
    let size = bytes.len();
    let mut first = load(bytes, 0);
    let mut second = load(bytes, size - 16) ^ K1;
    let mut third = load(bytes, size - 56) ^ K0;
    let mut head = weak_32(bytes, size - 64, len, second);
    let mut tail = weak_32(bytes, size - 32, mul(len, K1), K0);
    third = add(third, mul(shift_mix(head.1), K1));
    first = mul(add(third, first).rotate_right(39), K1);
    second = mul(second.rotate_right(33), K1);
    // The last 1 to 64 bytes are already in `head` and `tail`.
    for at in (0..size - 1).step_by(64).take((size - 1) / 64) {
        first = mul(
            add(add(add(first, second), head.0), load(bytes, at + 16)).rotate_right(37),
            K1,
        );
        second = mul(
            add(add(second, head.1), load(bytes, at + 48)).rotate_right(42),
            K1,
        );
        first ^= tail.1;
        second ^= head.0;
        third = (third ^ tail.0).rotate_right(33);
        head = weak_32(bytes, at, mul(head.1, K1), add(first, tail.0));
        tail = weak_32(bytes, at + 32, add(third, tail.1), second);
        std::mem::swap(&mut third, &mut first);
    }
    let high = add(
        add(mix_pair(head.0, tail.0), mul(shift_mix(second), K1)),
        third,
    );
    mix_pair(high, add(mix_pair(head.1, tail.1), first))
}

pub(super) fn fingerprint(bytes: &[u8]) -> u64 {
    let size = bytes.len();
    let len = u64::try_from(size).unwrap_or(u64::MAX);
    let hash = match size {
        0..=32 => up_to_32(bytes, len),
        33..=64 => up_to_64(bytes, len),
        _ => long(bytes, len),
    };
    let first = if size >= 8 { load(bytes, 0) } else { K0 };
    let last = if size >= 9 { load(bytes, size - 8) } else { K0 };
    match mix_pair(add(hash, last), first) {
        // 0 and 1 are reserved.
        reserved @ (0 | 1) => add(reserved, !1),
        hash => hash,
    }
}
