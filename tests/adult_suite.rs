use vetoc::compiler::{compile_bench_runner, compile_source};
use vetoc::error::Stage;

fn assert_ok(src: &str) -> String {
    compile_source(src, "adult.vt", ".", false).expect("Expected compilation success")
}

fn assert_err_stage(src: &str, expected: Stage) {
    let errs = compile_source(src, "adult.vt", ".", false).expect_err("Expected compilation error");
    assert!(errs.iter().any(|e| e.stage == expected), "Got errors: {:?}", errs);
}

#[test]
fn test_adult_pre_post_contracts_ok() {
    assert_ok(r#"
        #[pre("a + b <= 100")]
        #[post("result <= 100")]
        fn safe_sum(a: i32<0..60>, b: i32<0..40>) -> i32<0..100> {
            return a + b;
        }
        fn main() -> i32<0..100> {
            return safe_sum(50, 30);
        }
    "#);
}

#[test]
fn test_adult_pre_contract_violated() {
    assert_err_stage(r#"
        #[pre("x < 50")]
        fn bounded(x: i32<0..100>) -> i32<0..100> {
            return x;
        }
        fn main() -> i32<0..100> {
            return bounded(80);
        }
    "#, Stage::Verifier);
}

#[test]
fn test_adult_post_contract_violated() {
    assert_err_stage(r#"
        #[post("result < 10")]
        fn bad_post(x: i32<0..20>) -> i32<0..20> {
            return x;
        }
        fn main() -> i32<0..20> {
            return bad_post(15);
        }
    "#, Stage::Verifier);
}

#[test]
fn test_adult_loop_invariant_and_bitwise_proof() {
    assert_ok(r#"
        fn scan_ring(seq: i32<0..10000>) -> i32<0..63> {
            let idx: i32<0..63> = seq & 63;
            #[invariant("idx < 64")]
            while idx < 32 {
                prove((idx & 31) < 32);
                return idx;
            }
            return idx;
        }
        fn main() -> i32<0..63> {
            return scan_ring(123);
        }
    "#);
}

#[test]
fn test_adult_simd_and_ct_memcmp_intrinsics() {
    let c = assert_ok(r#"
        fn scan_sig(addr: i64<4096..65536>, sig: i64) -> i32<0..1> {
            let chunk: i64 = simd_load128(addr);
            let cmp: i64 = simd_cmpeq8(chunk, sig);
            let mask: i32<0..65535> = simd_movemask(cmp);
            if mask == 255 {
                return ct_memcmp(addr, 8192, 16);
            }
            return 0;
        }
        fn main() -> i32<0..1> {
            return scan_sig(4096, 0);
        }
    "#);
    assert!(c.contains("simd_load128"));
    assert!(c.contains("ct_memcmp"));
}

#[test]
fn test_adult_cfg_conditional_compilation() {
    let user_c = compile_source(r#"
        #[cfg("kernel")]
        fn mode_val() -> i32<0..10> { return 1; }
        #[cfg("user")]
        fn mode_val() -> i32<0..10> { return 2; }
        fn main() -> i32<0..10> { return mode_val(); }
    "#, "cfg.vt", ".", false).unwrap();
    assert!(user_c.contains("return 2;"));
}

#[test]
fn test_adult_stdlib_net_import_and_dce() {
    let c = assert_ok(r#"
        use "std/net.vt";
        fn unused_dead_fn() -> i32<0..0> { return 0; }
        fn main() -> u16<0..65515> {
            let hlen: u8<20..60> = ipv4_header_len(5);
            return ipv4_payload_len(1500, hlen);
        }
    "#);
    assert!(c.contains("ipv4_header_len"));
    assert!(!c.contains("unused_dead_fn"));
}

#[test]
fn test_adult_bench_runner() {
    let (c, cnt) = compile_bench_runner(r#"
        #[bench]
        fn bench_fast_mask() -> i32<0..63> {
            return 1023 & 63;
        }
    "#, "bench.vt", ".").unwrap();
    assert_eq!(cnt, 1);
    assert!(c.contains("[BENCH] bench_fast_mask"));
}

#[test]
fn test_adult_full_stdlib_security_modules() {
    assert_ok(r#"
        use "std/net.vt";
        use "std/pe.vt";
        use "std/scan.vt";
        use "std/fw.vt";

        fn inspect_packet_and_file() -> i32<0..1> {
            let hlen: u8<20..60> = ipv4_header_len(5);
            let plen: u16<0..65515> = ipv4_payload_len(512, hlen);
            if plen == 0 { return 0; }
            if !is_mz_magic(0x5A4D) || !is_pe_magic(0x00004550) { return 0; }
            let ok_pe: i32<0..1> = validate_pe_offset(128, 4096);
            if ok_pe == 0 { return 0; }
            if is_rwx_packed_section(0xE0000020) && is_high_entropy_packed(750) {
                let data: [u8; 64] = [0x90; 64];
                let _h: i32 = fnv1a_hash_buf(&data, 32);
                let act: FwAction = classify_tcp_scan(0x29);
                match act {
                    FwAction::LogAlert => return 1,
                    _ => return 0,
                }
            }
            return 0;
        }

        fn main() -> i32<0..1> {
            return inspect_packet_and_file();
        }
    "#);
}

#[test]
fn test_adult_elf_and_mem_stdlib() {
    assert_ok(r#"
        use "std/elf.vt";
        use "std/mem.vt";

        fn check_elf_and_ring() -> i32<0..1> {
            if !is_elf_magic(0x464C457F) || !is_supported_elf_arch(62) { return 0; }
            if !is_rwx_elf_segment(7) { return 0; }
            if validate_phdr_table(64, 8, 4096) == 0 { return 0; }
            if !is_page_aligned_4k(8192) { return 0; }
            let rc: RingCursor = RingCursor { head: 4095, tail: 0 };
            let nh: i32<0..4095> = rc.next_head();
            if nh == 0 { return 1; }
            return 0;
        }

        fn main() -> i32<0..1> {
            return check_elf_and_ring();
        }
    "#);
}


#[test]
fn test_adult_prelude_one_line_import() {
    assert_ok(r#"use "std/prelude.vt"; fn main() -> i32<0..1> { if ipv4_header_len(5) == 20 && is_mz_magic(0x5A4D) && is_elf_magic(0x464C457F) && is_page_aligned_4k(4096) { return 1; } return 0; }"#);
}


#[test]
fn test_adult_general_purpose_stdlib() {
    assert_ok(r#"use "std/prelude.vt"; fn main() -> i32<0..1000> { let a: i32<0..2147483647> = abs_i32(-42); let c: i32 = clamp_i32(150, 0, 100); let sq: i32<0..1000> = isqrt_u32(144); let low: u8 = to_lower_ascii(65); let mut bs: BitSet32 = BitSet32 { bits: 0 }; bs.add(3); bs.add(7); let mut rng: XorShift32 = XorShift32 { state: 12345 }; let _r: i64 = rng.next(); if a == 42 && c == 100 && sq == 12 && low == 97 && bs.has(3) && bs.len() == 2 { return sq; } return 0; }"#);
}
