//! SHA-512 `crypt(3)` (`$6$`) password hashing, compatible with glibc/libxcrypt `/etc/shadow`.
//! Implements Ulrich Drepper's "Unix crypt using SHA-256 and SHA-512" specification.

use sha2::{Digest, Sha512};

const ROUNDS_DEFAULT: usize = 5000;
const B64: &[u8] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Hashes `password` with `salt` (max 16 chars used) into `$6$<salt>$<hash>`.
pub fn sha512_crypt(password: &str, salt: &str) -> String {
    let key = password.as_bytes();
    let salt: String = salt.chars().take(16).collect();
    let s = salt.as_bytes();
    let rounds = ROUNDS_DEFAULT;

    // Digest B
    let mut b = Sha512::new();
    b.update(key);
    b.update(s);
    b.update(key);
    let db = b.finalize();

    // Digest A
    let mut a = Sha512::new();
    a.update(key);
    a.update(s);
    let mut n = key.len();
    while n > 64 {
        a.update(&db[..]);
        n -= 64;
    }
    a.update(&db[..n]);
    let mut n = key.len();
    while n > 0 {
        if n & 1 != 0 {
            a.update(&db[..]);
        } else {
            a.update(key);
        }
        n >>= 1;
    }
    let mut da = a.finalize();

    // Digest DP / sequence P
    let mut dp = Sha512::new();
    for _ in 0..key.len() {
        dp.update(key);
    }
    let dp = dp.finalize();
    let mut p = Vec::with_capacity(key.len());
    let mut n = key.len();
    while n >= 64 {
        p.extend_from_slice(&dp[..]);
        n -= 64;
    }
    p.extend_from_slice(&dp[..n]);

    // Digest DS / sequence S
    let mut ds = Sha512::new();
    for _ in 0..(16 + da[0] as usize) {
        ds.update(s);
    }
    let ds = ds.finalize();
    let mut sseq = Vec::with_capacity(s.len());
    let mut n = s.len();
    while n >= 64 {
        sseq.extend_from_slice(&ds[..]);
        n -= 64;
    }
    sseq.extend_from_slice(&ds[..n]);

    for r in 0..rounds {
        let mut c = Sha512::new();
        if r & 1 != 0 {
            c.update(&p);
        } else {
            c.update(&da[..]);
        }
        if r % 3 != 0 {
            c.update(&sseq);
        }
        if r % 7 != 0 {
            c.update(&p);
        }
        if r & 1 != 0 {
            c.update(&da[..]);
        } else {
            c.update(&p);
        }
        da = c.finalize();
    }

    let mut out = format!("$6${}$", salt);
    let order: [(usize, usize, usize); 21] = [
        (0, 21, 42), (22, 43, 1), (44, 2, 23), (3, 24, 45), (25, 46, 4), (47, 5, 26),
        (6, 27, 48), (28, 49, 7), (50, 8, 29), (9, 30, 51), (31, 52, 10), (53, 11, 32),
        (12, 33, 54), (34, 55, 13), (56, 14, 35), (15, 36, 57), (37, 58, 16), (59, 17, 38),
        (18, 39, 60), (40, 61, 19), (62, 20, 41),
    ];
    for (x, y, z) in order {
        let w = ((da[x] as u32) << 16) | ((da[y] as u32) << 8) | da[z] as u32;
        push_b64(&mut out, w, 4);
    }
    push_b64(&mut out, da[63] as u32, 2);
    out
}

fn push_b64(out: &mut String, mut w: u32, n: usize) {
    for _ in 0..n {
        out.push(B64[(w & 0x3f) as usize] as char);
        w >>= 6;
    }
}

/// Deterministic per-user salt so identical inputs produce identical (reproducible) generations.
pub fn deterministic_salt(user: &str, password: &str) -> String {
    let mut h = Sha512::new();
    h.update(b"graft-os-salt\0");
    h.update(user.as_bytes());
    h.update(b"\0");
    h.update(password.as_bytes());
    let d = h.finalize();
    d.iter().take(16).map(|b| B64[(*b & 0x3f) as usize] as char).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sha512_crypt_reference_vectors() {
        // From the SHA-crypt specification test vectors (default 5000 rounds)
        assert_eq!(
            sha512_crypt("Hello world!", "saltstring"),
            "$6$saltstring$svn8UoSVapNtMuq1ukKS4tPQd8iKwSMHWjl/O817G3uBnIFNjnQJuesI68u4OTLiBFdcbYEdFCoEOfaS35inz1"
        );
    }
}
