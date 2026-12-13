//! Closed verifier for the pinned stock x86/amd64/x32 -ENOSYS prefix.
//! No other cBPF instructions, arbitrary predicates, or suffix entries are
//! admitted. The reference comes from offline conversion and export, not the
//! observed process. Entering the suffix always reloads the audit architecture.
use super::{invalid, resources::is_sha};
use serde::{Deserialize, Serialize};
use std::io;

const LEN: usize = 14;
const I386: u32 = 0x4000_0003;
const AMD64: u32 = 0xc000_003e;
const X32: u32 = 1 << 30;
const ENOSYS: u32 = 0x50026;

type Insn = (u16, u8, u8, u32);
fn instruction(bytes: &[u8]) -> Insn {
    (
        u16::from_le_bytes(bytes[..2].try_into().unwrap()),
        bytes[2],
        bytes[3],
        u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
    )
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reference {
    pub i386_max: u32,
    pub amd64_max: u32,
    pub x32_max: u32,
    pub suffix_instructions: usize,
    pub suffix_sha256: String,
}

impl Reference {
    pub(super) fn validate(&self) -> io::Result<()> {
        if !(1..X32).contains(&self.i386_max)
            || !(1..X32).contains(&self.amd64_max)
            || !(X32 + 1..2 * X32).contains(&self.x32_max)
            || !(1..=4096 - LEN).contains(&self.suffix_instructions)
            || !is_sha(&self.suffix_sha256)
        {
            return Err(invalid("invalid independent stock seccomp reference"));
        }
        Ok(())
    }

    pub(super) fn verify(&self, bytes: &[u8]) -> io::Result<()> {
        self.validate()?;
        if bytes.len() != (LEN + self.suffix_instructions) * 8 {
            return Err(invalid("unexpected stock seccomp instruction count"));
        }
        let (stub, suffix) = bytes.split_at(LEN * 8);
        if instruction(suffix) != (0x20, 0, 0, 4) || crate::digest(suffix) != self.suffix_sha256 {
            return Err(invalid(
                "applied seccomp suffix differs from independent export",
            ));
        }
        let p = stub.chunks_exact(8).map(instruction).collect::<Vec<_>>();
        // Validate the syntax and jump targets of every instruction, including
        // any unvisited one. No jumps into the suffix other than to its entry.
        let maxima = [self.i386_max, self.amd64_max, self.x32_max];
        for (pc, &(op, jt, jf, k)) in p.iter().enumerate() {
            let in_bounds = |skip: u32| skip <= (LEN - pc - 1) as u32;
            let branch = in_bounds(jt.into()) && in_bounds(jf.into());
            let plain = jt == 0 && jf == 0;
            let valid = match op {
                0x20 => plain && matches!(k, 0 | 4),
                0x05 => plain && in_bounds(k),
                0x15 => branch && matches!(k, I386 | AMD64),
                0x25 => branch && maxima.contains(&k),
                0x45 => branch && k == X32,
                0x06 => plain && k == ENOSYS,
                _ => false,
            };
            if !valid {
                return Err(invalid("unrecognized stock ENOSYS prefix instruction"));
            }
        }
        // Equality partitions audit_arch into these three classes. Unsigned
        // `nr > k` flips at k+1 and bit 30 flips every 2^30, including for
        // the high-bit half. These are the complete classes for this grammar;
        // the constraints above do not admit predicates over other data.
        let cuts = [
            0,
            X32,
            2 * X32,
            3 * X32,
            self.i386_max + 1,
            self.amd64_max + 1,
            self.x32_max + 1,
        ];
        for arch in [0, I386, AMD64] {
            for nr in cuts {
                let expected = match arch {
                    I386 => nr > self.i386_max,
                    AMD64 if nr & X32 == 0 => nr > self.amd64_max,
                    AMD64 => nr > self.x32_max,
                    _ => false,
                };
                if returns_enosys(&p, arch, nr)? != expected {
                    return Err(invalid("applied stock ENOSYS prefix semantics differ"));
                }
            }
        }
        Ok(())
    }
}

fn returns_enosys(p: &[Insn], arch: u32, nr: u32) -> io::Result<bool> {
    #[derive(Clone, Copy)]
    enum Loaded {
        None,
        Arch,
        Syscall,
    }
    let mut loaded = Loaded::None;
    let mut pc = 0;
    while pc < LEN {
        let (op, yes, no, k) = p[pc];
        pc += 1;
        let jump = |test| usize::from(if test { yes } else { no });
        match (op, loaded) {
            (0x20, _) => {
                loaded = if k == 4 {
                    Loaded::Arch
                } else {
                    Loaded::Syscall
                }
            }
            (0x05, _) => pc += k as usize,
            (0x15, Loaded::Arch) => pc += jump(arch == k),
            (0x25, Loaded::Syscall) => pc += jump(nr > k),
            (0x45, Loaded::Syscall) => pc += jump(nr & k != 0),
            (0x06, _) => return Ok(true),
            _ => return Err(invalid("stock ENOSYS prefix tests the wrong field")),
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(p: &[Insn]) -> Vec<u8> {
        p.iter()
            .flat_map(|(op, a, b, k)| {
                let [o0, o1] = op.to_le_bytes();
                let [k0, k1, k2, k3] = k.to_le_bytes();
                [o0, o1, *a, *b, k0, k1, k2, k3]
            })
            .collect()
    }

    #[test]
    fn stock_prefix_checks_equivalence_not_observed_digest_membership() {
        let suffix = bytes(&[(0x20, 0, 0, 4), (0x06, 0, 0, 0x7fff_0000)]);
        let r = Reference {
            i386_max: 466,
            amd64_max: 466,
            x32_max: X32 + 547,
            suffix_instructions: 2,
            suffix_sha256: crate::digest(&suffix),
        };
        let mut p: [Insn; LEN] = [
            (0x20, 0, 0, 4),
            (0x15, 2, 0, I386),
            (0x15, 4, 0, AMD64),
            (5, 0, 0, 10),
            (0x20, 0, 0, 0),
            (0x25, 7, 0, 466),
            (5, 0, 0, 7),
            (0x20, 0, 0, 0),
            (0x45, 1, 0, X32),
            (0x25, 3, 1, 466),
            (0x25, 2, 0, X32 + 547),
            (5, 0, 0, 2),
            (5, 0, 0, 1),
            (6, 0, 0, ENOSYS),
        ];
        let verify =
            |prefix: &[Insn], tail: &[u8]| r.verify(&[bytes(prefix), tail.to_vec()].concat());
        assert!(verify(&p, &suffix).is_ok());
        // Independently reorder the architecture dispatch and keep equivalent
        // forward targets; this is not limited to observed Go map outputs.
        p[1] = (0x15, 5, 0, AMD64);
        p[2] = (0x15, 1, 0, I386);
        assert!(verify(&p, &suffix).is_ok());
        for (at, bad) in [
            (3, (5, 0, 0, 11)), // jump into the exact suffix past its reload
            (3, (5, 0, 0, u32::MAX)),
            (4, (0x20, 0, 0, 4)), // branch reads a different input
            (5, (0x25, 7, 0, 465)),
            (8, (0x45, 1, 0, 1 << 31)),
            (9, (0x25, 0, 1, 466)), // changed semantics with allowed syntax
            (12, (0x06, 0, 0, 0x7fff_0000)), // disallowed even if unreachable
            (13, (6, 0, 0, 0x50001)),
        ] {
            let mut changed = p;
            changed[at] = bad;
            assert!(verify(&changed, &suffix).is_err(), "mutation at {at}");
        }
        let mut changed = suffix.clone();
        changed[15] ^= 1;
        assert!(verify(&p, &changed).is_err());
        assert!(verify(&p, &suffix[..8]).is_err());
    }
}
