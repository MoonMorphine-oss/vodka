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
