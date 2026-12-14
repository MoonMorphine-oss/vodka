use super::*;
use std::arch::x86_64::{_andn_u32, _andn_u64};

#[test]
fn validate_andn_native() {
    assert!(
        std::is_x86_feature_detected!("bmi1"),
        "CPU does not support BMI1"
    );

    let mut seed = 0x1234_5678_9abc_def0u64;

    for case in 0..100_000 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let a = seed;

        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let b = seed;

        let native32 = unsafe {
            _andn_u32(a as u32, b as u32)
        };

        let emulated32 = bmi_bits(b, a, false, 0).0;

        assert_eq!(
            emulated32, u64::from(native32),
            "ANDN32 mismatch: case={case}, a={a:#x}, b={b:#x}"
        );

        let native64 = unsafe {
            _andn_u64(a, b)
        };

        let emulated64 = bmi_bits(b, a, true, 0).0;

        assert_eq!(
            emulated64, native64,
            "ANDN64 mismatch: case={case}, a={a:#x}, b={b:#x}"
        );
    }

    println!("ANDN: 200000 native comparisons passed");
}

#[test]
fn validate_andn_flags_native() {
    assert!(std::is_x86_feature_detected!("bmi1"));

    let defined_flags = CF | OF | SF | ZF;
    let mut seed = 0x9876_5432_1234_5678u64;

    for case in 0..100_000 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let a = seed;

        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let b = seed;

        let result32: u32;
        let flags32: u64;

        unsafe {
            std::arch::asm!(
                "andn {r:e}, {a:e}, {b:e}",
                "pushfq",
                "pop {f}",
                a = in(reg) a as u32,
                b = in(reg) b as u32,
                r = out(reg) result32,
                f = out(reg) flags32,
            );
        }

        let (emu32, clear32, ef32) =
            bmi_bits(b, a, false, 0);

        assert_eq!(emu32, u64::from(result32));
        assert_eq!(clear32, defined_flags);
        assert_eq!(
            ef32 & defined_flags,
            flags32 as u32 & defined_flags,
            "ANDN32 flags mismatch: case={case}"
        );

        let result64: u64;
        let flags64: u64;

        unsafe {
            std::arch::asm!(
                "andn {r}, {a}, {b}",
                "pushfq",
                "pop {f}",
                a = in(reg) a,
                b = in(reg) b,
                r = out(reg) result64,
                f = out(reg) flags64,
            );
        }

        let (emu64, clear64, ef64) =
            bmi_bits(b, a, true, 0);

        assert_eq!(emu64, result64);
        assert_eq!(clear64, defined_flags);
        assert_eq!(
            ef64 & defined_flags,
            flags64 as u32 & defined_flags,
            "ANDN64 flags mismatch: case={case}"
        );
    }

    println!("ANDN: 200000 assembly result and flag comparisons passed");
}
