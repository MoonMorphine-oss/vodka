//! Instructions of the console's processor that the host's may lack, done in
//! software.
//!
//! The title was compiled for the console's processor (Zen 2) and uses some
//! of its instructions that other processors do not have: `clzero`, `rdpru`,
//! `monitorx` and `mwaitx`, SSE4a's `extrq` and `insertq`, and `rdpid` and
//! `clwb`, which older processors lack. On a host without one, the
//! instruction raises an illegal-instruction exception; [`emulate`], called
//! by the crate's vectored handler on the faulting thread, does its work on
//! the thread's context and steps over it. Everything else is left to the
//! caller (`ud2`, the title's own trap, among it).
//!
//! The handler runs very often: the title zeroes memory with a `clzero` loop
//! all through a frame, one exception per 64-byte line. So that loop is
//! recognised and done whole in one exception, and Windows is asked as little
//! as possible. Whether memory may be written is asked once per region and
//! remembered per thread ([`Regions`]): a `VirtualQuery` walks the pages of
//! the region it answers for and takes milliseconds in the title's large
//! heaps. Whether the page after the faulting instruction's may be read, once
//! per instruction address ([`Answers`]). Nothing on the path of every
//! exception allocates or blocks.
//!
//! The decoding, the bit-field arithmetic and the loop's arithmetic touch no
//! Windows interface; the rest is compiled for Windows only.

use iced_x86::{Code, Decoder, DecoderError, DecoderOptions, OpKind, Register};
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
#[cfg(windows)]
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, FlushInstructionCache, M128A};
#[cfg(windows)]
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOCACHE, PAGE_READONLY, PAGE_READWRITE,
    PAGE_WRITECOMBINE, PAGE_WRITECOPY, VirtualProtect, VirtualQuery,
};
#[cfg(windows)]
use windows_sys::Win32::System::Performance::QueryPerformanceCounter;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessorNumber};

/// The host's page size: the faulting instruction's page is readable, the
/// next one need not be.
const PAGE: u64 = 0x1000;
/// The line `clzero` zeroes.
const LINE: u64 = 64;
/// The bytes decoded at `Rip`: the zeroing loop's four instructions at their
/// longest (15 bytes each).
const WINDOW: usize = 64;
/// The most bytes one exception zeroes in a loop; the loop resumes with the
/// next exception.
const ZERO_BUDGET: u64 = 1 << 30;
/// The answers a remembered region gives before it is forgotten, so that a
/// region freed or protected meanwhile does not stay writable for long.
const REGION_USES: u32 = 4096;
/// The lengths a `clwb` with a memory operand can have.
const CLWB_LEN: std::ops::RangeInclusive<u64> = 4..=15;
/// The bytes left in the faulting instruction's page from which the caller
/// tells a `clwb` (it reads no further than the page).
const CALLER_READS: u64 = 15;
/// The emulated count from which every power of two is reported.
const REPORT_FROM: u64 = 1 << 16;

/// The arithmetic flags in RFLAGS.
const CF: u32 = 1 << 0;
const PF: u32 = 1 << 2;
const AF: u32 = 1 << 4;
const ZF: u32 = 1 << 6;
const SF: u32 = 1 << 7;
const OF: u32 = 1 << 11;
const ARITHMETIC: u32 = CF | PF | AF | ZF | SF | OF;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BmiSource {
    Register(usize),
    Memory {
        base: Register,
        index: Register,
        scale: u32,
        displacement: u64,
    },
}

fn bmi_source(ins: &iced_x86::Instruction, operand: u32)
    -> Option<BmiSource>
{
    match ins.op_kind(operand) {
        OpKind::Register => {
            Some(BmiSource::Register(
                ins.op_register(operand).number()
            ))
        }
        OpKind::Memory => {
            if matches!(ins.memory_segment(),
                Register::FS | Register::GS)
            {
                return None;
            }

            let base = ins.memory_base();
            let index = ins.memory_index();

            if base.is_gpr32() || index.is_gpr32()
                || base == Register::EIP
            {
                return None;
            }

            Some(BmiSource::Memory {
                base: if base == Register::RIP {
                    Register::None
                } else {
                    base
                },
                index,
                scale: ins.memory_index_scale(),
                displacement: ins.memory_displacement64(),
            })
        }
        _ => None,
    }
}

/// The instructions handled, by what they do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    BmiBits {
        dst: usize,
        src: BmiSource,
        aux: usize,
        wide: bool,
        mode: u8,
    },
    CvtPsPh {
        dst: usize,
        src: usize,
        imm: u8,
    },
    CvtPhPs {
        dst: usize,
        src: usize,
    },
    Rorx {
        dst: usize,
        src: BmiSource,
        count: u32,
        wide: bool,
    },
    BmiShift {
        dst: usize,
        src: BmiSource,
        count: usize,
        wide: bool,
        mode: u8,
    },
    Mulx {
        hi: usize,
        lo: usize,
        src: BmiSource,
        wide: bool,
    },
    Blsi {
        dst: usize,
        src: BmiSource,
        wide: bool,
    },
    /// `clzero`; with an address-size prefix the address is EAX.
    Clzero {
        addr32: bool,
    },
    /// The title's zeroing loop at `Rip`: `clzero` (64-bit address), `add rax,
    /// 40h`, `cmp rax, limit`, `jb` back to the `clzero`. `limit` is a general
    /// register's number.
    ZeroLoop {
        limit: usize,
    },
    Rdpru,
    /// `rdpid`, into the general register of this number.
    Rdpid {
        reg: usize,
    },
    Monitorx,
    Mwaitx,
    /// `clwb`. `plain`: encoded as the caller's own handling knows it (`66`,
    /// a REX prefix or none, `0F AE`).
    Clwb {
        plain: bool,
    },
    /// SSE4a `extrq` on XMM register `dst`.
    Extrq {
        dst: usize,
        field: Field,
    },
    /// SSE4a `insertq` of XMM register `src`'s low bits into `dst`.
    Insertq {
        dst: usize,
        src: usize,
        field: Field,
    },
    /// A short jump where an instruction faulted: another thread put it over
    /// a `clwb` ([`jump_over`]) after this one faulted on it, so the thread
    /// resumes at the same address. Only the jump that function writes
    /// counts: two bytes, to the end of an instruction a `clwb` can be.
    Replaced,
}

/// Where an `extrq` or `insertq` takes its field's length and index from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    /// The two immediates, length first.
    Immediate { len: u8, index: u8 },
    /// The source register: its low quadword for `extrq`, its high one for
    /// `insertq` (see [`field_of`]).
    Register(usize),
}

impl Op {
    /// The name in the log, and the bit that says it was logged once.
    fn kind(self) -> (&'static str, u32) {
        match self {
            Op::Clzero { .. } => ("clzero", 1 << 0),
            Op::ZeroLoop { .. } => ("clzero loop", 1 << 1),
            Op::Rdpru => ("rdpru", 1 << 2),
            Op::Rdpid { .. } => ("rdpid", 1 << 3),
            Op::Monitorx => ("monitorx", 1 << 4),
            Op::Mwaitx => ("mwaitx", 1 << 5),
            Op::Clwb { .. } => ("clwb", 1 << 6),
            Op::Extrq { .. } => ("extrq", 1 << 7),
            Op::Insertq { .. } => ("insertq", 1 << 8),
            Op::Replaced => ("replaced clwb", 1 << 9),
            Op::BmiBits { mode: 0, .. } => ("andn", 1 << 18),
            Op::BmiBits { mode: 1, .. } => ("blsr", 1 << 19),
            Op::BmiBits { mode: 2, .. } => ("blsmsk", 1 << 20),
            Op::BmiBits { mode: 3, .. } => ("bextr", 1 << 21),
            Op::BmiBits { mode: 4, .. } => ("bzhi", 1 << 22),
            Op::BmiBits { mode: 5, .. } => ("pdep", 1 << 23),
            Op::BmiBits { .. } => ("pext", 1 << 24),
            Op::Blsi { .. } => ("blsi", 1 << 10),
            Op::Mulx { .. } => ("mulx", 1 << 11),
            Op::Rorx { .. } => ("rorx", 1 << 12),
            Op::BmiShift { mode: 0, .. } => ("shlx", 1 << 13),
            Op::BmiShift { mode: 1, .. } => ("shrx", 1 << 14),
            Op::BmiShift { .. } => ("sarx", 1 << 15),
            Op::CvtPsPh { .. } => ("vcvtps2ph", 1 << 16),
            Op::CvtPhPs { .. } => ("vcvtph2ps", 1 << 17),
        }
    }
}

/// What the bytes at an address are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Decoded {
    /// None: nothing of this module's.
    op: Option<Op>,
    /// The address after the instruction, or after the loop's `jb`.
    next: u64,
    /// The bytes ended before the answer was certain: the instruction at
    /// the address, or the loop that may follow a `clzero`, runs past them.
    short: bool,
}

/// What the bytes at `ip` are, decoded in 64-bit mode.
fn classify(bytes: &[u8], ip: u64) -> Decoded {
    let mut decoder = Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE);
    let ins = decoder.decode();
    let short = decoder.last_error() == DecoderError::NoMoreBytes;
    let next = ins.next_ip();
    let xmm = |i: u32| xmm_number(ins.op_register(i));
    let op = match ins.code() {
        Code::VEX_Andn_r32_r32_rm32 |
        Code::VEX_Andn_r64_r64_rm64 |
        Code::VEX_Pdep_r32_r32_rm32 |
        Code::VEX_Pdep_r64_r64_rm64 |
        Code::VEX_Pext_r32_r32_rm32 |
        Code::VEX_Pext_r64_r64_rm64
            if bmi_source(&ins, 2).is_some() =>
        {
            let mode = match ins.code() {
                Code::VEX_Andn_r32_r32_rm32 |
                Code::VEX_Andn_r64_r64_rm64 => 0,
                Code::VEX_Pdep_r32_r32_rm32 |
                Code::VEX_Pdep_r64_r64_rm64 => 5,
                _ => 6,
            };
            Some(Op::BmiBits {
                dst: ins.op0_register().number(),
                src: bmi_source(&ins, 2).unwrap(),
                aux: ins.op1_register().number(),
                wide: ins.op0_register().is_gpr64(),
                mode,
            })
        },
        Code::VEX_Blsr_r32_rm32 |
        Code::VEX_Blsr_r64_rm64 |
        Code::VEX_Blsmsk_r32_rm32 |
        Code::VEX_Blsmsk_r64_rm64
            if bmi_source(&ins, 1).is_some() =>
        {
            let mode = match ins.code() {
                Code::VEX_Blsr_r32_rm32 |
                Code::VEX_Blsr_r64_rm64 => 1,
                _ => 2,
            };
            Some(Op::BmiBits {
                dst: ins.op0_register().number(),
                src: bmi_source(&ins, 1).unwrap(),
                aux: 0,
                wide: ins.op0_register().is_gpr64(),
                mode,
            })
        },
        Code::VEX_Bextr_r32_rm32_r32 |
        Code::VEX_Bextr_r64_rm64_r64 |
        Code::VEX_Bzhi_r32_rm32_r32 |
        Code::VEX_Bzhi_r64_rm64_r64
            if bmi_source(&ins, 1).is_some() =>
        {
            let mode = match ins.code() {
                Code::VEX_Bextr_r32_rm32_r32 |
                Code::VEX_Bextr_r64_rm64_r64 => 3,
                _ => 4,
            };
            Some(Op::BmiBits {
                dst: ins.op0_register().number(),
                src: bmi_source(&ins, 1).unwrap(),
                aux: ins.op2_register().number(),
                wide: ins.op0_register().is_gpr64(),
                mode,
            })
        },
        Code::VEX_Vcvtps2ph_xmmm64_xmm_imm8
            => match (xmm(0), xmm(1)) {
                (Some(dst), Some(src)) => Some(Op::CvtPsPh {
                    dst, src, imm: ins.immediate8(),
                }),
                _ => None,
            },
        Code::VEX_Vcvtph2ps_xmm_xmmm64
            => match (xmm(0), xmm(1)) {
                (Some(dst), Some(src)) => Some(Op::CvtPhPs {
                    dst, src,
                }),
                _ => None,
            },
        Code::VEX_Rorx_r32_rm32_imm8 |
        Code::VEX_Rorx_r64_rm64_imm8
            if ins.op0_kind() == OpKind::Register
                && bmi_source(&ins, 1).is_some() =>
        {
            Some(Op::Rorx {
                dst: ins.op0_register().number(),
                src: bmi_source(&ins, 1).unwrap(),
                count: u32::from(ins.immediate8()),
                wide: ins.op0_register().is_gpr64(),
            })
        },
        Code::VEX_Shlx_r32_rm32_r32 |
        Code::VEX_Shlx_r64_rm64_r64 |
        Code::VEX_Shrx_r32_rm32_r32 |
        Code::VEX_Shrx_r64_rm64_r64 |
        Code::VEX_Sarx_r32_rm32_r32 |
        Code::VEX_Sarx_r64_rm64_r64
            if ins.op0_kind() == OpKind::Register
                && bmi_source(&ins, 1).is_some()
                && bmi_source(&ins, 2).is_some() =>
        {
            let mode = match ins.code() {
                Code::VEX_Shlx_r32_rm32_r32 |
                Code::VEX_Shlx_r64_rm64_r64 => 0,
                Code::VEX_Shrx_r32_rm32_r32 |
                Code::VEX_Shrx_r64_rm64_r64 => 1,
                _ => 2,
            };
            Some(Op::BmiShift {
                dst: ins.op0_register().number(),
                src: bmi_source(&ins, 1).unwrap(),
                count: ins.op2_register().number(),
                wide: ins.op0_register().is_gpr64(),
                mode,
            })
        },
        Code::VEX_Mulx_r32_r32_rm32 |
        Code::VEX_Mulx_r64_r64_rm64
            if ins.op0_kind() == OpKind::Register
                && bmi_source(&ins, 1).is_some()
                && bmi_source(&ins, 2).is_some() =>
        {
            Some(Op::Mulx {
                hi: ins.op0_register().number(),
                lo: ins.op1_register().number(),
                src: bmi_source(&ins, 2).unwrap(),
                wide: ins.op0_register().is_gpr64(),
            })
        },
        Code::VEX_Blsi_r32_rm32 | Code::VEX_Blsi_r64_rm64
            if ins.op0_kind() == OpKind::Register
                && bmi_source(&ins, 1).is_some() =>
        {
            Some(Op::Blsi {
                dst: ins.op0_register().number(),
                src: bmi_source(&ins, 1).unwrap(),
                wide: ins.op0_register().is_gpr64(),
            })
        },
        Code::Clzeroq => match zero_loop(&mut decoder, ip) {
            Tail::Loop { limit, end } => {
                return Decoded {
                    op: Some(Op::ZeroLoop { limit }),
                    next: end,
                    short: false,
                };
            }
            Tail::Not => Some(Op::Clzero { addr32: false }),
            Tail::Short => {
                return Decoded {
                    op: Some(Op::Clzero { addr32: false }),
                    next,
                    short: true,
                };
            }
        },
        Code::Clzerod => Some(Op::Clzero { addr32: true }),
        Code::Rdpru => Some(Op::Rdpru),
        Code::Rdpid_r64 => gpr_number(ins.op0_register()).map(|reg| Op::Rdpid { reg }),
        Code::Monitorxq | Code::Monitorxd => Some(Op::Monitorx),
        Code::Mwaitx => Some(Op::Mwaitx),
        Code::Clwb_m8 if ins.op0_kind() == OpKind::Memory => Some(Op::Clwb {
            plain: matches!(
                bytes,
                [0x66, 0x0f, 0xae, ..] | [0x66, 0x40..=0x4f, 0x0f, 0xae, ..]
            ),
        }),
        Code::Extrq_xmm_imm8_imm8 => xmm(0).map(|dst| Op::Extrq {
            dst,
            field: Field::Immediate {
                len: ins.immediate8(),
                index: ins.immediate8_2nd(),
            },
        }),
        Code::Extrq_xmm_xmm => match (xmm(0), xmm(1)) {
            (Some(dst), Some(src)) => Some(Op::Extrq {
                dst,
                field: Field::Register(src),
            }),
            _ => None,
        },
        Code::Insertq_xmm_xmm_imm8_imm8 => match (xmm(0), xmm(1)) {
            (Some(dst), Some(src)) => Some(Op::Insertq {
                dst,
                src,
                field: Field::Immediate {
                    len: ins.immediate8(),
                    index: ins.immediate8_2nd(),
                },
            }),
            _ => None,
        },
        Code::Insertq_xmm_xmm => match (xmm(0), xmm(1)) {
            (Some(dst), Some(src)) => Some(Op::Insertq {
                dst,
                src,
                field: Field::Register(src),
            }),
            _ => None,
        },
        Code::Jmp_rel8_64
            if ins.len() == 2 && CLWB_LEN.contains(&ins.near_branch_target().wrapping_sub(ip)) =>
        {
            Some(Op::Replaced)
        }
        _ => None,
    };
    Decoded { op, next, short }
}

/// What follows a `clzero`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tail {
    /// The zeroing loop, with its limit register's number and the address
    /// after its `jb`.
    Loop {
        limit: usize,
        end: u64,
    },
    Not,
    /// The bytes end before the loop could be told from other code.
    Short,
}

/// Whether the instructions after the `clzero` at `at` (the decoder is past
/// it) are the rest of the zeroing loop.
fn zero_loop(decoder: &mut Decoder<'_>, at: u64) -> Tail {
    // Each step decodes one instruction and checks it; the bytes running out
    // at any step leave the answer open.
    let mut next = || {
        let ins = decoder.decode();
        (decoder.last_error() != DecoderError::NoMoreBytes).then_some(ins)
    };
    let Some(add) = next() else {
        return Tail::Short;
    };
    let adds = matches!(
        add.code(),
        Code::Add_rm64_imm8 | Code::Add_rm64_imm32 | Code::Add_RAX_imm32
    ) && add.op0_kind() == OpKind::Register
        && add.op0_register() == Register::RAX
        && add.try_immediate(1).is_ok_and(|v| v == LINE);
    if !adds {
        return Tail::Not;
    }
    let Some(cmp) = next() else {
        return Tail::Short;
    };
    let limit = match cmp.code() {
        Code::Cmp_rm64_r64 | Code::Cmp_r64_rm64
            if cmp.op0_kind() == OpKind::Register
                && cmp.op1_kind() == OpKind::Register
                && cmp.op0_register() == Register::RAX
                && cmp.op1_register() != Register::RAX =>
        {
            gpr_number(cmp.op1_register())
        }
        _ => None,
    };
    let Some(limit) = limit else { return Tail::Not };
    let Some(jb) = next() else { return Tail::Short };
    if matches!(jb.code(), Code::Jb_rel8_64 | Code::Jb_rel32_64) && jb.near_branch_target() == at {
        Tail::Loop {
            limit,
            end: jb.next_ip(),
        }
    } else {
        Tail::Not
    }
}

/// A 64-bit general register's number in the encoding (RAX 0 to R15 15).
fn gpr_number(reg: Register) -> Option<usize> {
    reg.is_gpr64().then(|| reg.number())
}

/// An XMM register's number, for the 16 a context holds.
fn xmm_number(reg: Register) -> Option<usize> {
    (reg.is_xmm() && reg.number() < 16).then(|| reg.number())
}

/// The mask of a field of this length (six bits; 0 means 64).
fn field_mask(len: u8) -> u64 {
    match len & 63 {
        0 => u64::MAX,
        n => (1 << n) - 1,
    }
}

/// `extrq`: the field of `value` at `index`, moved down to bit 0 and
/// zero-extended. A field that runs past bit 63 gives the bits up to 63.
fn extrq(value: u64, len: u8, index: u8) -> u64 {
    (value >> (index & 63)) & field_mask(len)
}

/// `insertq`: `dst` with its field at `index` replaced by the low bits of
/// `src`. The bits of a field that would run past bit 63 are dropped.
fn insertq(dst: u64, src: u64, len: u8, index: u8) -> u64 {
    let mask = field_mask(len);
    let at = index & 63;
    (dst & !(mask << at)) | ((src & mask) << at)
}

/// A field's length and index as a register holds them: bits 5:0 and 13:8
/// of the quadword (`extrq`'s source's low one, `insertq`'s source's high
/// one).
fn field_of(control: u64) -> (u8, u8) {
    ((control & 63) as u8, ((control >> 8) & 63) as u8)
}

/// The arithmetic flags of `cmp a, b` (of `a - b`).
fn cmp_flags(a: u64, b: u64) -> u32 {
    let r = a.wrapping_sub(b);
    let mut flags = 0;
    if a < b {
        flags |= CF;
    }
    if (r as u8).count_ones().is_multiple_of(2) {
        flags |= PF;
    }
    if (a ^ b ^ r) & 0x10 != 0 {
        flags |= AF;
    }
    if r == 0 {
        flags |= ZF;
    }
    if r >> 63 != 0 {
        flags |= SF;
    }
    if ((a ^ b) & (a ^ r)) >> 63 != 0 {
        flags |= OF;
    }
    flags
}

/// A stretch of the zeroing loop's iterations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    /// Iterations run, 1 or more.
    iterations: u64,
    /// RAX after them.
    rax: u64,
    /// The arithmetic flags of the last one's `cmp`.
    flags: u32,
    /// That `cmp` found RAX below the limit: the loop goes on.
    more: bool,
}

/// The loop's next iterations from `rax`, `max` (1 or more) at most, as the
/// processor runs them: iteration k zeroes the line of `rax + 64k`, then
/// compares `rax + 64(k + 1)` with `limit`, going on while it is below. The
/// lines zeroed are the `iterations` lines from `rax`'s.
fn zero_loop_run(rax: u64, limit: u64, max: u64) -> Run {
    let start = u128::from(rax);
    let line = u128::from(LINE);
    // The iteration whose `cmp` first finds RAX not below, counted without
    // wrapping. RAX cannot wrap before it (a wrap passes every limit), only
    // at it: then the wrapped value is compared, as the processor does, and
    // the loop may go on from there.
    let until_end = (u128::from(limit).saturating_sub(start))
        .div_ceil(line)
        .max(1);
    let iterations = until_end.min(u128::from(max.max(1)));
    let after = (start + line * iterations) as u64;
    Run {
        iterations: iterations as u64,
        rax: after,
        flags: cmp_flags(after, limit),
        more: after < limit,
    }
}

/// Writable regions Windows named, remembered by a thread.
#[derive(Debug, Clone, Copy)]
struct Regions {
    /// Start, end, answers left (0: the slot is empty).
    slots: [(u64, u64, u32); 4],
    /// The slot the next region takes.
    next: usize,
}

impl Regions {
    const EMPTY: Regions = Regions {
        slots: [(0, 0, 0); 4],
        next: 0,
    };

    /// The end of a remembered region that holds `at`; each answer is one of
    /// the region's [`REGION_USES`].
    fn find(&mut self, at: u64) -> Option<u64> {
        let slot = self
            .slots
            .iter_mut()
            .find(|(start, end, uses)| *uses > 0 && *start <= at && at < *end)?;
        slot.2 -= 1;
        Some(slot.1)
    }

    fn remember(&mut self, start: u64, end: u64) {
        let i = self
            .slots
            .iter()
            .position(|s| s.2 == 0)
            .unwrap_or(self.next % self.slots.len());
        if let Some(slot) = self.slots.get_mut(i) {
            *slot = (start, end, REGION_USES);
        }
        self.next = (i + 1) % self.slots.len();
    }
}

/// How many reads of an `Answers` slot before re-checking Windows (larpcity #4362).
const ANSWER_USES: u32 = 4096;

/// Answers Windows gave a thread about the page after an instruction's: the
/// instruction's address, whether that page is readable, and remaining uses.
#[derive(Debug, Clone, Copy)]
struct Answers {
    slots: [Option<(u64, bool, u32)>; 4],
    next: usize,
}

impl Answers {
    const EMPTY: Answers = Answers {
        slots: [None; 4],
        next: 0,
    };

    fn get(&mut self, at: u64) -> Option<bool> {
        for slot in &mut self.slots {
            if let Some((a, readable, uses)) = slot
                && *a == at
                && *uses > 0
            {
                *uses -= 1;
                return Some(*readable);
            }
        }
        None
    }

    fn put(&mut self, at: u64, readable: bool) {
        let i = self.next % self.slots.len();
        if let Some(slot) = self.slots.get_mut(i) {
            *slot = Some((at, readable, ANSWER_USES));
        }
        self.next = (i + 1) % self.slots.len();
    }
}

#[cfg(windows)]
thread_local! {
    static REGIONS: std::cell::Cell<Regions> = const { std::cell::Cell::new(Regions::EMPTY) };
    static ANSWERS: std::cell::Cell<Answers> = const { std::cell::Cell::new(Answers::EMPTY) };
}

/// Exceptions handled (diagnostics).
#[cfg(windows)]
static EMULATED: AtomicU64 = AtomicU64::new(0);
/// Questions to Windows about memory (diagnostics).
#[cfg(windows)]
static QUERIES: AtomicU64 = AtomicU64::new(0);
/// Bytes the zeroing loops zeroed (diagnostics).
#[cfg(windows)]
static ZEROED: AtomicU64 = AtomicU64::new(0);
/// The kinds of [`Op`] logged once, by [`Op::kind`]'s bits.
#[cfg(windows)]
static LOGGED: AtomicU32 = AtomicU32::new(0);
/// A thread is replacing a `clwb` (see [`jump_over`]).
#[cfg(windows)]
static REPLACING: AtomicBool = AtomicBool::new(false);

/// Does the work of the instruction at `ctx.Rip` if it is one the console's
/// processor has and this one may lack. Returns -1
/// (`EXCEPTION_CONTINUE_EXECUTION`) when it did, `ctx` then holding the
/// state the instruction would have left; 0 when it did not, `ctx`
/// unchanged.
///
/// # Safety
/// `ctx` is the faulting thread's context, from the exception being dispatched.
#[cfg(windows)]
pub(crate) unsafe fn emulate(ctx: &mut CONTEXT) -> i32 {
    let rip = ctx.Rip;
    let mut bytes = [0u8; WINDOW];
    let room = (PAGE - (rip & (PAGE - 1))).min(WINDOW as u64) as usize;
    // SAFETY: `room` bytes from `Rip` stay inside its page, which the
    // processor fetched the instruction from.
    unsafe { std::ptr::copy_nonoverlapping(rip as *const u8, bytes.as_mut_ptr(), room) };
    let mut decoded = classify(bytes.get(..room).unwrap_or(&[]), rip);
    if decoded.short && room < WINDOW && next_page_readable(rip) {
        // SAFETY: the rest of the window lies in the page after `Rip`'s,
        // which Windows said is readable.
        unsafe { std::ptr::copy_nonoverlapping(rip as *const u8, bytes.as_mut_ptr(), WINDOW) };
        decoded = classify(&bytes, rip);
    }
    let Some(op) = decoded.op else { return 0 };
    // SAFETY: forwarded from the caller.
    if !unsafe { apply(ctx, op, decoded.next) } {
        return 0;
    }
    let (name, bit) = op.kind();
    if LOGGED.fetch_or(bit, Relaxed) & bit == 0 {
        tracing::debug!(
            at = format_args!("{rip:#x}"),
            "console instruction: emulating {name}"
        );
    }
    let count = EMULATED.fetch_add(1, Relaxed) + 1;
    if count >= REPORT_FROM && count.is_power_of_two() {
        let (thunk_aligned, thunk_unaligned) = clzero_thunk_stats();
        tracing::debug!(
            emulated = count,
            memory_queries = QUERIES.load(Relaxed),
            zeroed_mib = ZEROED.load(Relaxed) >> 20,
            thunk_aligned,
            thunk_unaligned,
            "console instructions"
        );
    }
    -1
}

/// Does `op`'s work on `ctx`, `next` the address after it. False when it
/// cannot be done (memory that may not be written), `ctx` then unchanged.
///
/// # Safety
/// As [`emulate`].
#[cfg(windows)]
unsafe fn apply(ctx: &mut CONTEXT, op: Op, next: u64) -> bool {
    match op {
        Op::Clzero { addr32 } => {
            let address = if addr32 {
                ctx.Rax & 0xffff_ffff
            } else {
                ctx.Rax
            };
            let line = address & !(LINE - 1);
            if writable_end(line).is_none() {
                return false;
            }
            // SAFETY: the line lies in a region Windows said is writable
            // (lines are aligned, regions are whole pages).
            unsafe { std::ptr::write_bytes(line as *mut u8, 0, LINE as usize) };
        }
        Op::ZeroLoop { limit } => {
            let Some(limit) = gpr(ctx, limit).map(|r| *r) else {
                return false;
            };
            // SAFETY: forwarded from the caller.
            return unsafe { zero(ctx, limit, next) };
        }
        Op::Rdpru => {
            // MPERF and APERF; any other register reads as zero.
            let value = if ctx.Rcx as u32 <= 1 {
                let mut count = 0i64;
                // SAFETY: writes the counter to a local.
                unsafe { QueryPerformanceCounter(&mut count) };
                count as u64
            } else {
                0
            };
            ctx.Rax = value & 0xffff_ffff;
            ctx.Rdx = value >> 32;
        }
        Op::Rdpid { reg } => {
            // SAFETY: no arguments; reads the thread's processor number.
            let processor = unsafe { GetCurrentProcessorNumber() };
            let Some(r) = gpr(ctx, reg) else { return false };
            *r = u64::from(processor);
        }
        Op::Monitorx => {}
        Op::Mwaitx => std::hint::spin_loop(),
        Op::Clwb { plain } => {
            let len = next.saturating_sub(ctx.Rip) as usize;
            // SAFETY: the instruction's bytes, which the processor fetched.
            let replaced = unsafe { jump_over(ctx.Rip, len) };
            // One that stays faults at every execution, and the title
            // writes whole buffers back with a loop of them: the caller
            // does such a loop in one exception, so it is left to the
            // caller wherever the caller knows it: in its plain encoding,
            // with enough of the page left for the caller to read.
            if !replaced && plain && PAGE - (ctx.Rip & (PAGE - 1)) >= CALLER_READS {
                return false;
            }
        }
        Op::Extrq { dst, field } => {
            // SAFETY: an exception's context carries the XMM registers.
            let xmm = unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters };
            let (len, index) = match field {
                Field::Immediate { len, index } => (len, index),
                Field::Register(src) => match xmm.get(src) {
                    Some(s) => field_of(s.Low),
                    None => return false,
                },
            };
            let Some(d) = xmm.get_mut(dst) else {
                return false;
            };
            *d = M128A {
                Low: extrq(d.Low, len, index),
                High: 0,
            };
        }
        Op::Insertq { dst, src, field } => {
            // SAFETY: as above.
            let xmm = unsafe { &mut ctx.Anonymous.FltSave.XmmRegisters };
            let Some(&s) = xmm.get(src) else { return false };
            let (len, index) = match field {
                Field::Immediate { len, index } => (len, index),
                Field::Register(_) => field_of(s.High as u64),
            };
            let Some(d) = xmm.get_mut(dst) else {
                return false;
            };
            *d = M128A {
                Low: insertq(d.Low, s.Low, len, index),
                High: 0,
            };
        }
        Op::BmiBits { dst, src, aux, wide, mode } => {
            let Some(value) = read_bmi_source(ctx, src, wide) else {
                return false;
            };
            let Some(other) = gpr(ctx, aux).map(|r| *r) else {
                return false;
            };
            let (result, clear, flags) =
                bmi_bits(value, other, wide, mode);
            let Some(target) = gpr(ctx, dst) else {
                return false;
            };
            *target = result;
            ctx.EFlags = (ctx.EFlags & !clear) | flags;
        }
        Op::Blsi { dst, src, wide } => {
            let Some(value) = read_bmi_source(ctx, src, wide) else {
                return false;
            };
            let mask = if wide { u64::MAX } else { 0xffff_ffff };
            let value = value & mask;
            let result = value & value.wrapping_neg();
            let sign = if wide { 1u64 << 63 } else { 1u64 << 31 };

            let Some(target) = gpr(ctx, dst) else {
                return false;
            };
            *target = result;

            let mut flags = 0u32;
            if value != 0 { flags |= CF; }
            if result == 0 { flags |= ZF; }
            if result & sign != 0 { flags |= SF; }

            ctx.EFlags = (ctx.EFlags & !(CF | ZF | SF | OF)) | flags;
        }
        Op::Mulx { hi, lo, src, wide } => {
            let Some(value) = read_bmi_source(ctx, src, wide) else {
                return false;
            };
            let (high, low) = mulx_parts(ctx.Rdx, value, wide);

            let Some(target) = gpr(ctx, lo) else {
                return false;
            };
            *target = low;

            let Some(target) = gpr(ctx, hi) else {
                return false;
            };
            *target = high;
        }
        Op::Rorx { dst, src, count, wide } => {
            let Some(value) = read_bmi_source(ctx, src, wide) else {
                return false;
            };
            let result = if wide {
                value.rotate_right(count & 63)
            } else {
                (value as u32).rotate_right(count & 31) as u64
            };
            let Some(target) = gpr(ctx, dst) else {
                return false;
            };
            *target = result;
        }
        Op::BmiShift { dst, src, count, wide, mode } => {
            let Some(value) = read_bmi_source(ctx, src, wide) else {
                return false;
            };
            let Some(amount) = gpr(ctx, count).map(|r| *r) else {
                return false;
            };
            let result = if wide {
                let n = (amount & 63) as u32;
                match mode {
                    0 => value << n,
                    1 => value >> n,
                    2 => ((value as i64) >> n) as u64,
                    _ => return false,
                }
            } else {
                let n = (amount & 31) as u32;
                let v = value as u32;
                match mode {
                    0 => (v << n) as u64,
                    1 => (v >> n) as u64,
                    2 => (((v as i32) >> n) as u32) as u64,
                    _ => return false,
                }
            };
            let Some(target) = gpr(ctx, dst) else {
                return false;
            };
            *target = result;
        }
        Op::CvtPsPh { dst, src, imm } => {
            let mode = if imm & 4 != 0 {
                ((ctx.MxCsr >> 13) & 3) as u8
            } else {
                imm & 3
            };

            let xmm = unsafe {
                &mut ctx.Anonymous.FltSave.XmmRegisters
            };

            let Some(&v) = xmm.get(src) else {
                return false;
            };

            let lanes = [
                v.Low as u32,
                (v.Low >> 32) as u32,
                v.High as u32,
                ((v.High as u64) >> 32) as u32,
            ];

            let mut packed = 0u64;

            for (i, bits) in lanes.into_iter().enumerate() {
                packed |= u64::from(fp32_to_fp16(bits, mode))
                    << (i * 16);
            }

            let Some(d) = xmm.get_mut(dst) else {
                return false;
            };

            *d = M128A { Low: packed, High: 0 };
        }

        Op::CvtPhPs { dst, src } => {
            let xmm = unsafe {
                &mut ctx.Anonymous.FltSave.XmmRegisters
            };

            let Some(&v) = xmm.get(src) else {
                return false;
            };

            let a = fp16_to_fp32(v.Low as u16);
            let b = fp16_to_fp32((v.Low >> 16) as u16);
            let c = fp16_to_fp32((v.Low >> 32) as u16);
            let e = fp16_to_fp32((v.Low >> 48) as u16);

            let Some(d) = xmm.get_mut(dst) else {
                return false;
            };

            *d = M128A {
                Low: u64::from(a) | (u64::from(b) << 32),
                High: (u64::from(c) | (u64::from(e) << 32)) as i64,
            };
        }

        Op::Replaced => return true,
    }
    ctx.Rip = next;
    true
}

/// The zeroing loop at `ctx.Rip`, `end` the address after its `jb`: runs
/// it to its end, region by region, or until a line that may not be written
/// or [`ZERO_BUDGET`]; then `Rip` stays at the `clzero` and the loop goes on
/// from there (with a fault of the processor's own at a line it may not
/// write). False when not even the first line may be written.
///
/// # Safety
/// As [`emulate`].
#[cfg(windows)]
unsafe fn zero(ctx: &mut CONTEXT, limit: u64, end: u64) -> bool {
    let mut rax = ctx.Rax;
    let mut flags = None;
    let mut zeroed = 0u64;
    let mut done = false;
    while zeroed < ZERO_BUDGET {
        let line = rax & !(LINE - 1);
        let Some(region_end) = writable_end(line) else {
            break;
        };
        let fits = region_end.saturating_sub(line) / LINE;
        let run = zero_loop_run(rax, limit, fits.min((ZERO_BUDGET - zeroed) / LINE));
        let bytes = run.iterations * LINE;
        // SAFETY: `run.iterations` lines from `line`'s, which fit in the
        // writable region that holds it.
        unsafe { std::ptr::write_bytes(line as *mut u8, 0, bytes as usize) };
        zeroed += bytes;
        rax = run.rax;
        flags = Some(run.flags);
        if !run.more {
            done = true;
            break;
        }
    }
    let Some(flags) = flags else { return false };
    ZEROED.fetch_add(zeroed, Relaxed);
    ctx.Rax = rax;
    ctx.EFlags = (ctx.EFlags & !ARITHMETIC) | flags;
    if done {
        ctx.Rip = end;
    }
    true
}

#[cfg(windows)]
fn read_bmi_source(
    ctx: &mut CONTEXT,
    src: BmiSource,
    wide: bool,
) -> Option<u64> {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    match src {
        BmiSource::Register(reg) => gpr(ctx, reg).map(|r| *r),
        BmiSource::Memory {
            base, index, scale, displacement
        } => {
            let b = if base == Register::None {
                0
            } else {
                *gpr(ctx, gpr_number(base)?)?
            };

            let i = if index == Register::None {
                0
            } else {
                *gpr(ctx, gpr_number(index)?)?
            };

            let address = b
                .wrapping_add(i.wrapping_mul(u64::from(scale)))
                .wrapping_add(displacement);

            let mut bytes = [0u8; 8];
            let mut copied = 0usize;
            let len = if wide { 8 } else { 4 };

            if address == 0
                || address.checked_add(len as u64).is_none()
            {
                return None;
            }

            let ok = unsafe {
                ReadProcessMemory(
                    GetCurrentProcess(),
                    address as *const _,
                    bytes.as_mut_ptr().cast(),
                    len,
                    &mut copied,
                )
            };

            if ok == 0 || copied != len {
                return None;
            }

            Some(u64::from_le_bytes(bytes))
        }
    }
}

/// The general register of this number in `ctx`.
#[cfg(windows)]
fn gpr(ctx: &mut CONTEXT, number: usize) -> Option<&mut u64> {
    Some(match number {
        0 => &mut ctx.Rax,
        1 => &mut ctx.Rcx,
        2 => &mut ctx.Rdx,
        3 => &mut ctx.Rbx,
        4 => &mut ctx.Rsp,
        5 => &mut ctx.Rbp,
        6 => &mut ctx.Rsi,
        7 => &mut ctx.Rdi,
        8 => &mut ctx.R8,
        9 => &mut ctx.R9,
        10 => &mut ctx.R10,
        11 => &mut ctx.R11,
        12 => &mut ctx.R12,
        13 => &mut ctx.R13,
        14 => &mut ctx.R14,
        15 => &mut ctx.R15,
        _ => return None,
    })
}

/// What Windows says of the region that holds `at`.
#[cfg(windows)]
fn query(at: u64) -> Option<MEMORY_BASIC_INFORMATION> {
    QUERIES.fetch_add(1, Relaxed);
    // SAFETY: the structure is plain data, which VirtualQuery fills.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: asks about an address, any address, into a local.
    (unsafe { VirtualQuery(at as *const _, &mut info, size) } != 0).then_some(info)
}

/// The end of the writable region that holds `at`, or None if `at` may not
/// be written. Writable: committed, read-write or execute-read-write (a
/// caching modifier aside; a guard page is not). Asks Windows only when the
/// thread remembers no such region.
#[cfg(windows)]
fn writable_end(at: u64) -> Option<u64> {
    let remembered = REGIONS.try_with(|r| {
        let mut regions = r.get();
        let end = regions.find(at);
        r.set(regions);
        end
    });
    if let Ok(Some(end)) = remembered {
        return Some(end);
    }
    let info = query(at)?;
    let protect = info.Protect & !(PAGE_NOCACHE | PAGE_WRITECOMBINE);
    if info.State != MEM_COMMIT || (protect != PAGE_READWRITE && protect != PAGE_EXECUTE_READWRITE)
    {
        return None;
    }
    let start = info.BaseAddress as u64;
    let end = start.saturating_add(info.RegionSize as u64);
    let _ = REGIONS.try_with(|r| {
        let mut regions = r.get();
        regions.remember(start, end);
        r.set(regions);
    });
    Some(end)
}

/// Whether the page after the one holding `rip` is readable, asked once per
/// address and thread.
#[cfg(windows)]
fn next_page_readable(rip: u64) -> bool {
    let remembered = ANSWERS.try_with(|a| {
        let mut answers = a.get();
        let readable = answers.get(rip);
        a.set(answers);
        readable
    });
    if let Ok(Some(readable)) = remembered {
        return readable;
    }
    let page = (rip & !(PAGE - 1)).wrapping_add(PAGE);
    let readable = query(page).is_some_and(|info| {
        let readable = [
            PAGE_READONLY,
            PAGE_READWRITE,
            PAGE_WRITECOPY,
            PAGE_EXECUTE_READ,
            PAGE_EXECUTE_READWRITE,
            PAGE_EXECUTE_WRITECOPY,
        ];
        info.State == MEM_COMMIT
            && info.Protect & PAGE_GUARD == 0
            && readable.contains(&(info.Protect & 0xff))
    });
    let _ = ANSWERS.try_with(|a| {
        let mut answers = a.get();
        answers.put(rip, readable);
        a.set(answers);
    });
    readable
}

/// Puts a short jump to the next instruction over the first two bytes of
/// the `len`-byte instruction at `at`, so that a `clwb` there does not fault
/// again. Another thread may be running the same code, so the two bytes
/// change in one atomic store, which it sees whole or not at all (one that
/// faulted before it finds the jump and resumes: [`Op::Replaced`]); that
/// needs them inside one aligned 8-byte word, as they are at seven addresses
/// of eight. One thread replaces at a time, so that each gives the page back
/// the protection it found. False where any of this cannot be had: the
/// instruction is as it was.
///
/// # Safety
/// `len` bytes at `at` are code of the process.
#[cfg(windows)]
unsafe fn jump_over(at: u64, len: usize) -> bool {
    let word = at & !7;
    let shift = 8 * (at - word);
    // `EB rel8`: the displacement counts from the jump's end.
    let Some(Ok(displacement)) = len.checked_sub(2).map(i8::try_from) else {
        return false;
    };
    if shift > 48 {
        return false;
    }
    if REPLACING.swap(true, std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    let jump = (0xeb | u64::from(displacement as u8) << 8) << shift;
    let mask = 0xffff << shift;
    let mut old = 0;
    // SAFETY: an aligned word of code, made writable while it changes and
    // given its protection back; the store is atomic, so a thread running
    // the code sees the old instruction or the jump.
    let replaced = unsafe {
        let writable = VirtualProtect(word as *const _, 8, PAGE_EXECUTE_READWRITE, &mut old) != 0;
        if writable {
            let cell = AtomicU64::from_ptr(word as *mut u64);
            let _ = cell.fetch_update(Relaxed, Relaxed, |v| Some((v & !mask) | jump));
            VirtualProtect(word as *const _, 8, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), at as *const _, 2);
        }
        writable
    };
    REPLACING.store(false, std::sync::atomic::Ordering::Release);
    replaced
}

#[cfg(windows)]
const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
#[cfg(windows)]
const ZERO_THUNK_SIZE: usize = 128;
#[cfg(windows)]
const THUNK_STATS_PAGE_OFFSET: usize = 4096;
#[cfg(windows)]
const THUNK_ALIGNED_HITS_OFFSET: usize = 0;
#[cfg(windows)]
const THUNK_UNALIGNED_FALLBACKS_OFFSET: usize = 64;

#[cfg(windows)]
static THUNK_STATS_PAGES: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// Returns `(aligned_hits, unaligned_fallbacks)` recorded across all patched
/// `clzero` zeroing thunks when diagnostic counters are enabled, or `(0, 0)`.
#[cfg(windows)]
pub fn clzero_thunk_stats() -> (u64, u64) {
    let pages = THUNK_STATS_PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let mut aligned = 0u64;
    let mut unaligned = 0u64;
    for &page in pages.iter() {
        unsafe {
            aligned = aligned.saturating_add(
                AtomicU64::from_ptr((page + THUNK_ALIGNED_HITS_OFFSET) as *mut u64).load(Relaxed),
            );
            unaligned = unaligned.saturating_add(
                AtomicU64::from_ptr((page + THUNK_UNALIGNED_FALLBACKS_OFFSET) as *mut u64)
                    .load(Relaxed),
            );
        }
    }
    (aligned, unaligned)
}

/// Whether the host processor natively implements AMD's `CLZERO` instruction
/// (CPUID leaf `0x8000_0008`, EBX bit 0).
#[cfg(windows)]
fn host_has_clzero() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let max_ext = std::arch::x86_64::__cpuid(0x8000_0000).eax;
        if max_ext < 0x8000_0008 {
            return false;
        }
        let ext = std::arch::x86_64::__cpuid(0x8000_0008);
        ext.ebx & 1 != 0
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Whether load-time `clzero` loop patching is enabled (`LARP_PATCH_CLZERO`,
/// on by default when the host CPU lacks `CLZERO`).
#[cfg(windows)]
fn clzero_patch_enabled() -> bool {
    std::env::var_os("LARP_PATCH_CLZERO")
        .and_then(|v| v.into_string().ok())
        .is_none_or(|v| {
            let v = v.trim();
            v != "0" && !v.eq_ignore_ascii_case("off")
        })
}

#[cfg(windows)]
fn clzero_stats_env_enabled() -> bool {
    std::env::var_os("LARP_CLZERO_STATS")
        .and_then(|v| v.into_string().ok())
        .is_some_and(|v| {
            let v = v.trim();
            v == "1"
                || v.eq_ignore_ascii_case("on")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes")
        })
}

#[cfg(windows)]
fn clzero_stats_enabled() -> bool {
    cfg!(feature = "diagnostics") || clzero_stats_env_enabled()
}

#[cfg(windows)]
fn maybe_start_clzero_stats_reporter() {
    if !clzero_stats_env_enabled() {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("clzero-stats".into())
            .spawn(|| {
                let mut last = (0u64, 0u64, 0u64);
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(10));
                    let (aligned, unaligned) = clzero_thunk_stats();
                    let emulated = EMULATED.load(Relaxed);
                    if (aligned, unaligned, emulated) == last {
                        continue;
                    }
                    last = (aligned, unaligned, emulated);
                    let total = aligned.saturating_add(unaligned);
                    let aligned_pct = if total > 0 {
                        (aligned as f64) * 100.0 / (total as f64)
                    } else {
                        0.0
                    };
                    tracing::info!(
                        aligned_hits = aligned,
                        unaligned_fallbacks = unaligned,
                        aligned_pct = format_args!("{aligned_pct:.4}%"),
                        veh_emulated = emulated,
                        veh_queries = QUERIES.load(Relaxed),
                        "clzero thunk stats"
                    );
                }
            });
    });
}

#[cfg(windows)]
fn fill_nops(mut buf: &mut [u8]) {
    const NOPS: [&[u8]; 9] = [
        &[0x90],
        &[0x66, 0x90],
        &[0x0F, 0x1F, 0x00],
        &[0x0F, 0x1F, 0x40, 0x00],
        &[0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
        &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
    ];
    while !buf.is_empty() {
        let n = buf.len().min(NOPS.len());
        buf[..n].copy_from_slice(NOPS[n - 1]);
        buf = &mut buf[n..];
    }
}

#[cfg(windows)]
fn emit_lock_inc_rip(code: &mut Vec<u8>, thunk_offset: usize, counter_off: usize) {
    let next_rip = thunk_offset + code.len() + 8;
    let disp = i32::try_from(counter_off as i64 - next_rip as i64)
        .expect("clzero thunk counter within rip-rel32 reach");
    code.extend_from_slice(&[0xF0, 0x48, 0xFF, 0x05]);
    code.extend_from_slice(&disp.to_le_bytes());
}

/// Builds a leaf native x86-64 zeroing thunk for `Op::ZeroLoop { limit }`
/// (`larpcity/larp#4648`).
#[cfg(windows)]
fn build_zero_loop_thunk(
    limit: u8,
    thunk_offset: usize,
    stats_page_offset: Option<usize>,
) -> Vec<u8> {
    debug_assert!(limit != 0 && limit != 4 && limit < 16);
    let cmp_rex = 0x48u8 | ((limit >> 3) << 2);
    let cmp_modrm = 0xC0u8 | ((limit & 7) << 3);

    let mut code = Vec::with_capacity(112);
    // test al, 0x3f; jnz .unaligned
    code.extend_from_slice(&[0xA8, 0x3F, 0x75, 0x00]);
    let jnz_disp_at = code.len() - 1;

    if let Some(stats_off) = stats_page_offset {
        emit_lock_inc_rip(&mut code, thunk_offset, stats_off + THUNK_ALIGNED_HITS_OFFSET);
    }

    let aligned_start = code.len();
    code.extend_from_slice(&[0x48, 0xC7, 0x00, 0, 0, 0, 0]);
    for off in [8u8, 16, 24, 32, 40, 48, 56] {
        code.extend_from_slice(&[0x48, 0xC7, 0x40, off, 0, 0, 0, 0]);
    }
    code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x40]);
    code.extend_from_slice(&[cmp_rex, 0x39, cmp_modrm]);
    let aligned_rel = (aligned_start as isize) - ((code.len() as isize) + 2);
    code.extend_from_slice(&[0x72, aligned_rel as i8 as u8]);
    code.push(0xC3);

    let unaligned_entry = code.len();
    let jnz_rel = (unaligned_entry as isize) - ((jnz_disp_at as isize) + 1);
    code[jnz_disp_at] = jnz_rel as i8 as u8;
    if let Some(stats_off) = stats_page_offset {
        emit_lock_inc_rip(
            &mut code,
            thunk_offset,
            stats_off + THUNK_UNALIGNED_FALLBACKS_OFFSET,
        );
    }
    let unaligned_loop_start = code.len();
    code.extend_from_slice(&[0x0F, 0x01, 0xFC]);
    code.extend_from_slice(&[0x48, 0x83, 0xC0, 0x40]);
    code.extend_from_slice(&[cmp_rex, 0x39, cmp_modrm]);
    let unaligned_rel = (unaligned_loop_start as isize) - ((code.len() as isize) + 2);
    code.extend_from_slice(&[0x72, unaligned_rel as i8 as u8]);
    code.push(0xC3);

    debug_assert!(code.len() <= ZERO_THUNK_SIZE);
    code
}

#[cfg(windows)]
fn emit_zero_thunks(block: *mut u8, with_stats: bool) -> anyhow::Result<usize> {
    let stats_off = with_stats.then_some(THUNK_STATS_PAGE_OFFSET);
    unsafe {
        std::ptr::write_bytes(block, 0xCC, 4096);
        if with_stats {
            std::ptr::write_bytes(block.add(THUNK_STATS_PAGE_OFFSET), 0, 4096);
        }
    }
    for reg in 1..16u8 {
        if reg == 4 {
            continue;
        }
        let thunk_offset = usize::from(reg) * ZERO_THUNK_SIZE;
        let code = build_zero_loop_thunk(reg, thunk_offset, stats_off);
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), block.add(thunk_offset), code.len());
        }
    }
    let mut old = 0;
    if unsafe { VirtualProtect(block as _, 4096, PAGE_EXECUTE_READ, &mut old) } == 0 {
        anyhow::bail!(
            "VirtualProtect(clzero thunks) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    unsafe { FlushInstructionCache(GetCurrentProcess(), block as _, 4096) };
    Ok(block as usize)
}

#[cfg(windows)]
fn find_zero_loops(code: &[u8], at: usize) -> Vec<(usize, usize, u8)> {
    let mut sites = Vec::new();
    let mut i = 0;
    while i + 12 <= code.len() {
        if code[i] == 0x0F && code[i + 1] == 0x01 && code[i + 2] == 0xFC {
            if i > 0 && code[i - 1] == 0x67 {
                i += 3;
                continue;
            }
            let end = (i + WINDOW).min(code.len());
            let ip = (at + i) as u64;
            let decoded = classify(&code[i..end], ip);
            if let Some(Op::ZeroLoop { limit }) = decoded.op {
                let len = (decoded.next - ip) as usize;
                if limit != 0 && limit != 4 && limit < 16 && len >= 5 && i + len <= code.len() {
                    sites.push((i, len, limit as u8));
                    i += len;
                    continue;
                }
            }
        }
        i += 1;
    }
    sites
}

#[cfg(windows)]
fn patch_zero_loop_sites(
    code: &mut [u8],
    at: usize,
    thunks: usize,
    sites: &[(usize, usize, u8)],
) -> anyhow::Result<usize> {
    for &(off, len, limit) in sites {
        let target = thunks + usize::from(limit) * ZERO_THUNK_SIZE;
        let rel = target as i64 - (at + off + 5) as i64;
        let Ok(rel) = i32::try_from(rel) else {
            anyhow::bail!("clzero thunk out of rel32 reach");
        };
        code[off] = 0xE8;
        code[off + 1..off + 5].copy_from_slice(&rel.to_le_bytes());
        fill_nops(&mut code[off + 5..off + len]);
    }
    Ok(sites.len())
}

/// On hosts without native `CLZERO`, rewrites every `clzero` zeroing loop in
/// executable sections of the freshly mapped image into a `call` to a native
/// register-preserving zeroing thunk, eliminating `#UD` VEH traps.
///
/// # Safety
/// `base` is the mapped image described by `info`, and no title code is
/// running in it yet.
#[cfg(windows)]
pub(crate) unsafe fn patch_clzero_loops(
    base: usize,
    info: &larp_pe::ImageInfo,
) -> anyhow::Result<usize> {
    if host_has_clzero() {
        return Ok(0);
    }
    maybe_start_clzero_stats_reporter();
    if !clzero_patch_enabled() {
        return Ok(0);
    }
    let mut section_sites: Vec<(usize, usize, Vec<(usize, usize, u8)>)> = Vec::new();
    for section in info
        .sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
    {
        let start = base + section.rva as usize;
        let len = section.virtual_size as usize;
        if len < 12 {
            continue;
        }
        let code = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        let sites = find_zero_loops(code, start);
        if !sites.is_empty() {
            section_sites.push((start, len, sites));
        }
    }
    if section_sites.is_empty() {
        return Ok(0);
    }
    let with_stats = clzero_stats_enabled();
    let block_len = if with_stats { 8192 } else { 4096 };
    let block = crate::tls::near_block(base, info.size_of_image as usize, block_len)?;
    let thunks = emit_zero_thunks(block, with_stats)?;
    if with_stats {
        THUNK_STATS_PAGES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(thunks + THUNK_STATS_PAGE_OFFSET);
    }
    let mut patched = 0;
    for (start, len, sites) in section_sites {
        let mut old = 0;
        if unsafe { VirtualProtect(start as _, len, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            anyhow::bail!(
                "VirtualProtect(clzero code) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        let code = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
        let res = patch_zero_loop_sites(code, start, thunks, &sites);
        unsafe {
            VirtualProtect(start as _, len, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), start as _, len);
        }
        patched += res?;
    }
    tracing::info!(
        patched,
        stats = with_stats,
        "clzero: patched zeroing loops into native thunks"
    );
    Ok(patched)
}

#[cfg(all(test, windows))]
mod clzero_patch_tests {
    use super::*;

    #[test]
    fn zero_loop_thunks_decode_cleanly_for_all_limit_regs() {
        for with_stats in [false, true] {
            let stats_off = with_stats.then_some(THUNK_STATS_PAGE_OFFSET);
            for reg in 1..16u8 {
                if reg == 4 {
                    continue;
                }
                let thunk_offset = usize::from(reg) * ZERO_THUNK_SIZE;
                let bytes = build_zero_loop_thunk(reg, thunk_offset, stats_off);
                assert!(bytes.len() <= ZERO_THUNK_SIZE);
                if with_stats {
                    let base_ip = 0x10_0000u64;
                    let mut dec = Decoder::with_ip(
                        64,
                        &bytes,
                        base_ip + thunk_offset as u64,
                        DecoderOptions::NONE,
                    );
                    let mut inc_targets = Vec::new();
                    while dec.can_decode() {
                        let ins = dec.decode();
                        assert_ne!(dec.last_error(), DecoderError::InvalidInstruction);
                        if ins.code() == Code::Inc_rm64 && ins.has_lock_prefix() {
                            inc_targets.push(ins.ip_rel_memory_address() - base_ip);
                        }
                    }
                    assert_eq!(
                        inc_targets,
                        vec![
                            (THUNK_STATS_PAGE_OFFSET + THUNK_ALIGNED_HITS_OFFSET) as u64,
                            (THUNK_STATS_PAGE_OFFSET + THUNK_UNALIGNED_FALLBACKS_OFFSET) as u64,
                        ],
                        "reg={reg} stats counter targets"
                    );
                }
                let clzero_pos = bytes
                    .windows(3)
                    .position(|w| w == [0x0F, 0x01, 0xFC])
                    .expect("cold unaligned clzero loop present");
                let d = classify(&bytes[clzero_pos..], 0x1000 + clzero_pos as u64);
                assert_eq!(d.op, Some(Op::ZeroLoop { limit: usize::from(reg) }));
            }
        }
    }

    #[test]
    fn find_and_patch_zero_loops_rewrites_matching_site_and_skips_clzerod() {
        let loop_bytes: [u8; 12] = [
            0x0F, 0x01, 0xFC,
            0x48, 0x83, 0xC0, 0x40,
            0x48, 0x39, 0xD0,
            0x72, 0xF4,
        ];
        let mut buf = vec![0x90u8; 64];
        buf[4] = 0x67;
        buf[5..17].copy_from_slice(&loop_bytes);
        buf[24..36].copy_from_slice(&loop_bytes);

        let at = 0x0000_7FF6_8000_0000usize;
        let thunks = 0x0000_7FF6_8010_0000usize;
        let sites = find_zero_loops(&buf, at);
        assert_eq!(sites, vec![(24, 12, 2)]);

        let count = patch_zero_loop_sites(&mut buf, at, thunks, &sites).unwrap();
        assert_eq!(count, 1);
        assert_eq!(buf[24], 0xE8);
        let expected_rel = (thunks + 2 * ZERO_THUNK_SIZE) as i64 - (at + 24 + 5) as i64;
        assert_eq!(&buf[25..29], &i32::try_from(expected_rel).unwrap().to_le_bytes());
        assert_eq!(&buf[29..36], &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(&buf[5..17], &loop_bytes);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn native_zero_thunk_executes_and_zeroes_aligned_range_preserving_regs() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree,
        };
        let page = unsafe {
            VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
        } as *mut u8;
        assert!(!page.is_null());
        let base = emit_zero_thunks(page, false).unwrap();
        #[repr(C, align(64))]
        struct AlignedBuf([u8; 64 * 7]);
        let mut buf = AlignedBuf([0xA5; 64 * 7]);
        let start = buf.0.as_mut_ptr().wrapping_add(64) as u64;
        let limit = buf.0.as_mut_ptr().wrapping_add(64 * 6) as u64;
        let thunk_addr = base + 2 * ZERO_THUNK_SIZE;
        let end_rax: u64;
        let out_rdx: u64;
        let out_r8: u64;
        let zf_set: u8;
        unsafe {
            std::arch::asm!(
                "call {thunk}",
                "sete cl",
                thunk = in(reg) thunk_addr,
                inout("rax") start => end_rax,
                inout("rdx") limit => out_rdx,
                inout("r8") 0x1234_5678_9ABC_DEF0u64 => out_r8,
                out("cl") zf_set,
            );
        }
        assert_eq!(end_rax, limit);
        assert_eq!(out_rdx, limit);
        assert_eq!(out_r8, 0x1234_5678_9ABC_DEF0);
        assert_eq!(zf_set, 1, "final cmp rax, rdx should set ZF when equal");
        assert!(buf.0[..64].iter().all(|&b| b == 0xA5));
        assert!(buf.0[64..64 * 6].iter().all(|&b| b == 0));
        assert!(buf.0[64 * 6..].iter().all(|&b| b == 0xA5));
        unsafe { VirtualFree(page as _, 0, MEM_RELEASE) };
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn forced_unaligned_thunk_clzero_emulates_through_emulate_on_any_cpu() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree,
        };
        let page = unsafe {
            VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
        } as *mut u8;
        assert!(!page.is_null());
        let base = emit_zero_thunks(page, false).unwrap();

        #[repr(C, align(64))]
        struct AlignedBuf([u8; 64 * 6]);
        let mut buf = AlignedBuf([0x5A; 64 * 6]);

        for &reg in &[2u8, 9, 12, 15] {
            let thunk_start = base + usize::from(reg) * ZERO_THUNK_SIZE;
            let thunk_bytes = unsafe {
                std::slice::from_raw_parts(thunk_start as *const u8, ZERO_THUNK_SIZE)
            };
            let clzero_off = thunk_bytes
                .windows(3)
                .position(|w| w == [0x0F, 0x01, 0xFC])
                .expect("cold clzero present in thunk");
            let clzero_rip = (thunk_start + clzero_off) as u64;

            for &(off, align_limit) in &[(1usize, false), (7, true), (63, false)] {
                buf.0.fill(0x5A);
                let start_u = buf.0.as_mut_ptr().wrapping_add(64 + off) as u64;
                let limit_u = if align_limit {
                    buf.0.as_mut_ptr().wrapping_add(64 * 3) as u64
                } else {
                    buf.0.as_mut_ptr().wrapping_add(64 * 3 + off) as u64
                };
                let mut ctx: CONTEXT = unsafe { std::mem::zeroed() };
                ctx.Rip = clzero_rip;
                ctx.Rax = start_u;
                *gpr(&mut ctx, usize::from(reg)).expect("valid limit reg") = limit_u;

                let emulated_before = EMULATED.load(Relaxed);
                let status = unsafe { emulate(&mut ctx) };
                assert_eq!(status, -1);
                assert!(EMULATED.load(Relaxed) > emulated_before);
                assert_eq!(unsafe { *(ctx.Rip as *const u8) }, 0xC3);
                let expected_rax = buf.0.as_mut_ptr().wrapping_add(64 * 3 + off) as u64;
                assert_eq!(ctx.Rax, expected_rax);
                assert_eq!(ctx.EFlags & CF, 0);
                assert_eq!(ctx.EFlags & ZF != 0, !align_limit);
                assert!(buf.0[..64].iter().all(|&b| b == 0x5A));
                assert!(buf.0[64..64 * 3].iter().all(|&b| b == 0));
                assert!(buf.0[64 * 3..].iter().all(|&b| b == 0x5A));
            }
        }
        unsafe { VirtualFree(page as _, 0, MEM_RELEASE) };
    }
}


fn mulx_parts(a: u64, b: u64, wide: bool) -> (u64, u64) {
    if wide {
        let product = (a as u128) * (b as u128);
        ((product >> 64) as u64, product as u64)
    } else {
        let product = (a as u32 as u64) * (b as u32 as u64);
        (product >> 32, product & 0xffff_ffff)
    }
}

#[cfg(test)]
mod rosetta_bmi_tests {
    use super::*;

    #[test]
    fn mulx_memory_decode() {
        let d = classify(
            &[0xc4, 0xe2, 0xfb, 0xf6, 0x44, 0x24, 0x20],
            0x1000,
        );

        assert_eq!(d.op, Some(Op::Mulx {
            hi: 0,
            lo: 0,
            src: BmiSource::Memory {
                base: Register::RSP,
                index: Register::None,
                scale: 1,
                displacement: 0x20,
            },
            wide: true,
        }));

        assert_eq!(d.next, 0x1007);
    }

    #[cfg(windows)]
    #[test]
    fn bmi_memory_read() {
        let value = 0x1122334455667788u64;
        let mut ctx: CONTEXT = unsafe { std::mem::zeroed() };
        ctx.Rsp = (&value as *const u64) as u64;

        let src = BmiSource::Memory {
            base: Register::RSP,
            index: Register::None,
            scale: 1,
            displacement: 0,
        };

        assert_eq!(
            read_bmi_source(&mut ctx, src, true),
            Some(value)
        );

        assert_eq!(
            read_bmi_source(&mut ctx, src, false),
            Some(0x55667788)
        );

        ctx.Rsp = 0;

        assert_eq!(
            read_bmi_source(&mut ctx, src, true),
            None
        );
    }

    #[test]
    fn mulx_decode() {
        let d = classify(&[0xc4, 0xe2, 0xfb, 0xf6, 0xc0], 0x1000);
        assert_eq!(d.op, Some(Op::Mulx {
            hi: 0, lo: 0, src: BmiSource::Register(0), wide: true,
        }));
        assert_eq!(d.next, 0x1005);
    }

    #[test]
    fn mulx_arithmetic() {
        assert_eq!(mulx_parts(3, 7, true), (0, 21));
        assert_eq!(mulx_parts(u64::MAX, 2, true),
                   (1, u64::MAX - 1));
        assert_eq!(mulx_parts(0xffff_ffff, 2, false),
                   (1, 0xffff_fffe));
    }
}


fn fp16_to_fp32(h: u16) -> u32 {
    let sign = u32::from(h & 0x8000) << 16;
    let exp = u32::from((h >> 10) & 31);
    let frac = u32::from(h & 1023);

    match exp {
        0 if frac == 0 => sign,
        0 => {
            let mut m = frac;
            let mut e = 113u32;
            while m & 1024 == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((m & 1023) << 13)
        }
        31 if frac == 0 => sign | 0x7f800000,
        31 => sign | 0x7fc00000 | (frac << 13),
        _ => sign | ((exp + 112) << 23) | (frac << 13),
    }
}

fn fp32_to_fp16(bits: u32, mode: u8) -> u16 {
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 255) as i32;
    let frac = bits & 0x7fffff;
    let negative = sign != 0;

    if exp == 255 {
        return sign | if frac == 0 {
            0x7c00
        } else {
            0x7e00 | ((frac >> 13) as u16)
        };
    }

    if exp == 0 && frac == 0 {
        return sign;
    }

    let overflow = || {
        sign | match mode {
            0 => 0x7c00,
            1 if negative => 0x7c00,
            2 if !negative => 0x7c00,
            _ => 0x7bff,
        }
    };

    let e = exp - 112;

    if e >= 31 {
        return overflow();
    }

    let mantissa = if exp == 0 {
        frac
    } else {
        frac | 0x800000
    };

    let shift = if e > 0 { 13 } else { 14 - e };

    let (q, remainder, halfway) = if shift >= 32 {
        (0u32, mantissa != 0, false)
    } else {
        let q = mantissa >> shift;
        let r = mantissa & ((1u32 << shift) - 1);
        let half = 1u32 << (shift - 1);
        (q, r != 0, r > half || (r == half && q & 1 != 0))
    };

    let increment = match mode {
        0 => halfway,
        1 => negative && remainder,
        2 => !negative && remainder,
        _ => false,
    };

    let rounded = q + u32::from(increment);

    let result = if e > 0 {
        ((e as u32 - 1) << 10) + rounded
    } else {
        rounded
    };

    if result >= 0x7c00 {
        return overflow();
    }

    sign | result as u16
}

#[cfg(test)]
mod rosetta_f16c_tests {
    use super::*;

    #[test]
    fn f16c_decode() {
        let d = classify(
            &[0xc4, 0xe3, 0x79, 0x1d, 0xf0, 0x03],
            0x1000,
        );

        assert_eq!(d.op, Some(Op::CvtPsPh {
            dst: 0, src: 6, imm: 3,
        }));

        assert_eq!(d.next, 0x1006);
    }

    #[test]
    fn f16c_conversion() {
        assert_eq!(fp32_to_fp16(1.0f32.to_bits(), 0), 0x3c00);
        assert_eq!(fp32_to_fp16((-2.0f32).to_bits(), 0), 0xc000);
        assert_eq!(fp32_to_fp16(65504.0f32.to_bits(), 0), 0x7bff);
        assert_eq!(fp32_to_fp16(f32::INFINITY.to_bits(), 0), 0x7c00);
        assert_eq!(fp16_to_fp32(0x3c00), 1.0f32.to_bits());
        assert_eq!(fp16_to_fp32(0xc000), (-2.0f32).to_bits());
        assert_eq!(fp16_to_fp32(0x0001), 0x33800000);
    }

    #[test]
    fn f16c_rounding() {
        let v = 1.00048828125f32;

        assert_eq!(fp32_to_fp16(v.to_bits(), 0), 0x3c00);
        assert_eq!(fp32_to_fp16(v.to_bits(), 1), 0x3c00);
        assert_eq!(fp32_to_fp16(v.to_bits(), 2), 0x3c01);
        assert_eq!(fp32_to_fp16(v.to_bits(), 3), 0x3c00);
    }
}


fn bmi_bits(value: u64, aux: u64, wide: bool, mode: u8)
    -> (u64, u32, u32)
{
    let width = if wide { 64u32 } else { 32u32 };
    let mask = if wide { u64::MAX } else { 0xffff_ffff };
    let value = value & mask;
    let aux = aux & mask;
    let sign = 1u64 << (width - 1);

    let mut flags = 0u32;

    let (result, clear) = match mode {
        0 => ((!aux) & value, CF | OF | SF | ZF),

        1 => {
            if value == 0 { flags |= CF; }
            (value & value.wrapping_sub(1), CF | OF | SF | ZF)
        }

        2 => {
            if value == 0 { flags |= CF; }
            (value ^ value.wrapping_sub(1), CF | OF | SF | ZF)
        }

        3 => {
            let start = (aux & 255) as u32;
            let len = ((aux >> 8) & 255) as u32;
            let result = if start >= width || len == 0 {
                0
            } else {
                let n = len.min(width - start);
                let m = if n == 64 {
                    u64::MAX
                } else {
                    (1u64 << n) - 1
                };
                (value >> start) & m
            };
            (result, CF | OF | ZF)
        }

        4 => {
            let index = (aux & 255) as u32;
            let result = if index >= width {
                flags |= CF;
                value
            } else {
                value & ((1u64 << index) - 1)
            };
            (result, CF | OF | SF | ZF)
        }

        5 | 6 => {
            let mut bits = value;
            let mut packed = 0u64;
            let mut index = 0u32;

            while bits != 0 {
                let bit = bits.trailing_zeros();

                if mode == 5 {
                    packed |= ((aux >> index) & 1) << bit;
                } else {
                    packed |= ((aux >> bit) & 1) << index;
                }

                bits &= bits - 1;
                index += 1;
            }

            (packed, 0)
        }

        _ => unreachable!(),
    };

    let result = result & mask;

    if clear & ZF != 0 && result == 0 {
        flags |= ZF;
    }

    if clear & SF != 0 && result & sign != 0 {
        flags |= SF;
    }

    (result, clear, flags)
}

#[cfg(test)]
mod rosetta_bmi_extended_tests {
    use super::*;

    #[test]
    fn andn_decode() {
        let d = classify(
            &[0xc4, 0xe2, 0x68, 0xf2, 0xc0],
            0x1000,
        );
        assert_eq!(d.op, Some(Op::BmiBits {
            dst: 0,
            src: BmiSource::Register(0),
            aux: 2,
            wide: false,
            mode: 0,
        }));
        assert_eq!(d.next, 0x1005);
    }

    #[test]
    fn bmi_arithmetic() {
        assert_eq!(bmi_bits(0xff, 0xf0, false, 0).0, 0x0f);
        assert_eq!(bmi_bits(0b1100, 0, false, 1).0, 0b1000);
        assert_eq!(bmi_bits(0b1100, 0, false, 2).0, 0b0111);
        assert_eq!(bmi_bits(0xf0, 0x0404, false, 3).0, 0xf);
        assert_eq!(bmi_bits(0xff, 4, false, 4).0, 0xf);
        assert_eq!(bmi_bits(0x55, 0xf, false, 5).0, 0x55);
        assert_eq!(bmi_bits(0x55, 0x55, false, 6).0, 0xf);
    }

    #[test]
    fn bmi_flags_and_boundaries() {
        assert_eq!(bmi_bits(0, 0, false, 1).2, CF | ZF);
        assert_eq!(bmi_bits(0, 0, false, 2).0, 0xffff_ffff);
        assert_eq!(bmi_bits(0, 0, false, 2).2, CF | SF);
        assert_eq!(bmi_bits(0xff, 32, false, 4).2, CF);
        assert_eq!(bmi_bits(u64::MAX, 64, true, 4).0, u64::MAX);
        assert_eq!(bmi_bits(u64::MAX, 0x4000, true, 3).0, u64::MAX);
        assert_eq!(bmi_bits(u64::MAX, 0, false, 0).0, 0xffff_ffff);
        assert_eq!(bmi_bits(u64::MAX, u64::MAX, true, 5).1, 0);
        assert_eq!(bmi_bits(u64::MAX, u64::MAX, true, 6).1, 0);
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod bmi_validation;
