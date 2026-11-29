use vetoc::compiler::{
    compile_project_manifest, compile_source, compile_test_runner, compile_to_asm,
    compile_to_asm_arch,
};
use vetoc::error::Stage;

fn assert_ok(src: &str) -> String {
    match compile_source(src, "test.vt", ".", false) {
        Ok(c) => c,
        Err(errs) => panic!("Expected successful compilation, got errors:\n{:?}", errs),
    }
}

fn assert_err_stage(src: &str, expected: Stage) {
    match compile_source(src, "test.vt", ".", false) {
        Ok(_) => panic!(
            "Expected error at stage {:?}, but compilation succeeded!",
            expected
        ),
        Err(errs) => assert!(
            errs.iter().any(|e| e.stage == expected),
            "Expected stage {:?}, got: {:?}",
            expected,
            errs
        ),
    }
}

#[test]
fn test_ok_basic_ranges_and_flow() {
    assert_ok(
        r#"
        fn clamp_add(a: i32<0..100>, b: i32<0..50>) -> i32<0..150> {
            let sum: i32<0..150> = a + b;
            prove(sum <= 150);
            return sum;
        }
        fn main() -> i32<0..150> {
            return clamp_add(40, 25);
        }
    "#,
    );
}

#[test]
fn test_err_range_overflow() {
    assert_err_stage(
        r#"
        fn main() -> i32<0..100> {
            let a: i32<0..80> = 70;
            let b: i32<0..50> = 40;
            let c: i32<0..100> = a + b;
            return c;
        }
    "#,
        Stage::Verifier,
    );
}

#[test]
fn test_err_div_by_zero() {
    assert_err_stage(
        r#"
        fn main() -> i32 {
            let d: i32<0..10> = 5;
            return 100 / d;
        }
    "#,
        Stage::Verifier,
    );
}

#[test]
fn test_err_array_out_of_bounds() {
    assert_err_stage(
        r#"
        fn main() -> i32 {
            let arr: [i32<0..10>; 4] = [0; 4];
            let idx: i32<0..4> = 4;
            return arr[idx];
        }
    "#,
        Stage::Verifier,
    );
}

#[test]
fn test_err_mut_ref_aliasing() {
    assert_err_stage(
        r#"
        struct Pair { a: i32<0..10>, b: i32<0..10> }
        fn swap_bad(p1: &mut Pair, p2: &mut Pair) -> i32<0..0> { return 0; }
        fn main() -> i32<0..0> {
            let mut p: Pair = Pair { a: 1, b: 2 };
            return swap_bad(&mut p, &mut p);
        }
    "#,
        Stage::TypeCheck,
    );
}

#[test]
fn test_err_non_exhaustive_enum_match() {
    assert_err_stage(
        r#"
        enum Mode { Idle, Active, Error }
        fn check(m: Mode) -> i32<0..1> {
            match m {
                Mode::Idle => return 0,
                Mode::Active => return 1,
            }
            return 0;
        }
        fn main() -> i32<0..1> { return check(Mode::Idle); }
    "#,
        Stage::Verifier,
    );
}

#[test]
fn test_ok_algebraic_enum_payload_and_match_binding() {
    assert_ok(
        r#"
        enum IoResult { Ok(u8<0..200>), Err(u8<1..10>) }
        fn unwrap_or_zero(r: IoResult) -> i32<0..200> {
            match r {
                IoResult::Ok(val) => return val,
                IoResult::Err(_) => return 0,
            }
            return 0;
        }
        fn main() -> i32<0..200> {
            return unwrap_or_zero(IoResult::Ok(150));
        }
    "#,
    );
}

#[test]
fn test_ok_impl_methods_and_mut_self() {
    assert_ok(
        r#"
        struct Cursor { row: i32<0..24>, col: i32<0..79> }
        impl Cursor {
            fn move_to(&mut self, r: i32<0..24>, c: i32<0..79>) -> () {
                self.row = r;
                self.col = c;
                return;
            }
            fn get_col(&self) -> i32<0..79> { return self.col; }
        }
        fn main() -> i32<0..79> {
            let mut cur: Cursor = Cursor { row: 0, col: 0 };
            cur.move_to(10, 42);
            return cur.get_col();
        }
    "#,
    );
}

#[test]
fn test_ok_verified_mmio_and_port_driver_without_unsafe() {
    assert_ok(
        r#"
        #[mmio(0xB8000..0xB8FA0)]
        #[port(0x3D4..0x3D5)]
        fn write_vga_cell(offset: i32<0..1999>, ch: u8) -> () {
            let addr: i32<753664..757662> = 0xB8000 + offset * 2;
            mem_write8(addr, ch);
            port_out8(0x3D4, 15);
            return;
        }
        #[mmio(0xB8000..0xB8FA0)]
        #[port(0x3D4..0x3D5)]
        fn main() -> i32<0..0> {
            write_vga_cell(160, 'V');
            return 0;
        }
    "#,
    );
}

#[test]
fn test_err_transitive_capability_violation() {
    assert_err_stage(
        r#"
        #[port(0x60..0x64)]
        fn reset_kbd() -> () { port_out8(0x64, 0xFE); return; }
        fn innocent_helper() -> () { reset_kbd(); return; }
        fn main() -> i32<0..0> { innocent_helper(); return 0; }
    "#,
        Stage::Verifier,
    );
}

#[test]
fn test_ok_layer1_bool_unit_and_full_integer_types() {
    assert_ok(
        r#"
        struct Flags { ready: bool, small: i8, big: u32, ptr_sz: usize }
        fn check_flag(f: bool, offset: u16) -> () {
            if f && offset < 1000 { return; }
            return;
        }
        fn main() -> u8 {
            let fl: Flags = Flags { ready: true, small: -42, big: 3000000000, ptr_sz: 4096 };
            check_flag(fl.ready, 512);
            if fl.ready != false { return 1; }
            return 0;
        }
    "#,
    );
}

#[test]
fn test_ok_layer1_relational_var_bounds_in_while() {
    assert_ok(
        r#"
        fn last_byte(buf: &[u8; 16], len: i32<0..16>) -> i32 {
            let mut i: i32<0..64> = 0;
            let mut total: i32<0..20000> = 0;
            while i < len {
                total = buf[i];
                i += 1;
            }
            return total;
        }
        fn main() -> i32 {
            let data: [u8; 16] = [1; 16];
            return last_byte(&data, 8);
        }
    "#,
    );
}

#[test]
fn test_ok_layer1_terminates_and_max_cycles() {
    assert_ok(
        r#"
        #[terminates]
        #[max_cycles(64)]
        fn bounded_poll() -> i32<0..64> {
            let mut count: i32<0..64> = 0;
            while count < 32 { count += 1; }
            return count;
        }
        fn main() -> i32<0..64> { return bounded_poll(); }
    "#,
    );
}

#[test]
fn test_err_layer1_infinite_loop_in_terminates_fn() {
    assert_err_stage(
        r#"
        #[terminates]
        fn hang_driver() -> () { loop { cpu_halt(); } return; }
        fn main() -> i32<0..0> { hang_driver(); return 0; }
    "#,
        Stage::Verifier,
    );
}

#[test]
fn test_ok_layer1_linear_resource_consumed_safely() {
    assert_ok(
        r#"
        #[linear]
        struct SpinLockGuard { lock_id: u8 }
        fn acquire_lock(id: u8) -> SpinLockGuard { return SpinLockGuard { lock_id: id }; }
        fn release_lock(g: SpinLockGuard) -> () { return; }
        fn main() -> i32<0..0> {
            let guard: SpinLockGuard = acquire_lock(1);
            release_lock(guard);
            return 0;
        }
    "#,
    );
}

#[test]
fn test_err_layer1_linear_resource_leak_blocked() {
    assert_err_stage(
        r#"
        #[linear]
        struct SpinLockGuard { lock_id: u8 }
        fn acquire_lock(id: u8) -> SpinLockGuard { return SpinLockGuard { lock_id: id }; }
        fn main() -> i32<0..0> {
            let forgotten: SpinLockGuard = acquire_lock(1);
            return 0;
        }
    "#,
        Stage::Verifier,
    );
}

#[test]
fn test_ok_layer2_typestate_machine_init_order() {
    assert_ok(
        r#"
        #[ensures(GdtReady)]
        fn init_gdt() -> () { return; }
        #[requires(GdtReady)]
        #[ensures(PagingOn)]
        fn enable_paging() -> () { return; }
        #[requires(PagingOn)]
        fn map_kernel_heap() -> () { return; }
        fn main() -> i32<0..0> { init_gdt(); enable_paging(); map_kernel_heap(); return 0; }
    "#,
    );
}

#[test]
fn test_err_layer2_typestate_wrong_hw_init_order() {
    assert_err_stage(
        r#"
        #[ensures(GdtReady)]
        fn init_gdt() -> () { return; }
        #[requires(GdtReady)]
        fn enable_paging() -> () { return; }
        fn main() -> i32<0..0> { enable_paging(); init_gdt(); return 0; }
    "#,
        Stage::Verifier,
    );
}

#[test]
fn test_err_layer2_kernel_stack_overflow_blocked() {
    let src = r#"
        fn huge_frame() -> i32<0..0> {
            let buf: [i32; 5000] = [0; 5000];
            return 0;
        }
        fn main() -> i32<0..0> { return huge_frame(); }
    "#;
    let errs = compile_source(src, "stack_ovf.vt", ".", true)
        .expect_err("20KB stack frame must be blocked by kernel stack analyzer");
    assert!(errs
        .iter()
        .any(|e| e.message.contains("Zero-Stack-Overflow")));
}

#[test]
fn test_ok_layer2_bitstruct_hardware_register() {
    let src = r#"
        bitstruct PageEntry: u32 {
            present: u1,
            rw: u1,
            user: u1,
            reserved: u9,
            frame: u20,
        }
        fn main() -> u32 {
            let pte: PageEntry = PageEntry { present: 1, rw: 1, user: 0, reserved: 0, frame: 1024 };
            return pte.frame;
        }
    "#;
    let c_code = compile_source(src, "bitstruct.vt", ".", false).expect("bitstruct must compile");
    assert!(c_code.contains("uint32_t present : 1;"));
    assert!(c_code.contains("uint32_t frame : 20;"));
}

#[test]
fn test_err_layer2_bitstruct_field_overflow() {
    assert_err_stage(
        r#"
        bitstruct PageEntry: u32 { present: u1, frame: u20 }
        fn main() -> i32<0..0> {
            let bad: PageEntry = PageEntry { present: 2, frame: 0 };
            return 0;
        }
    "#,
        Stage::Verifier,
    );
}

#[test]
fn test_ok_layer2_irq_safe_and_no_alloc_handler() {
    assert_ok(
        r#"
        #[irq_safe]
        #[no_alloc]
        #[lock_free]
        fn fast_timer_isr(ticks: u32<0..1000000>) -> u32 { return ticks + 1; }
        fn main() -> u32 { return fast_timer_isr(10); }
    "#,
    );
}

#[test]
fn test_err_layer2_lock_inside_interrupt_blocked() {
    assert_err_stage(
        r#"
#[locks]
fn take_spinlock() -> () { return; }
#[interrupt]
fn bad_isr() -> () { take_spinlock(); return; }
fn main() -> i32<0..0> { return 0; }
"#,
        Stage::Verifier,
    );
}
#[test]
fn test_ok_layer2_verified_inline_asm_with_contracts() {
    let src = r#"
#[port(0x80..0x80)]
fn io_wait_asm() -> () {
asm!("outb %al, %dx", clobbers: "eax, edx");
return;
}
#[port(0x80..0x80)]
fn main() -> i32<0..0> { io_wait_asm(); return 0; }
"#;
    let c_code = compile_source(src, "inline_asm.vt", ".", true)
        .expect("Verified asm! with #[port] must compile");
    assert!(c_code.contains("outb %al, %dx"));
}
#[test]
fn test_err_layer2_inline_asm_port_without_contract_blocked() {
    assert_err_stage(
        r#"
fn rogue_asm() -> () { asm!("outb %al, %dx", clobbers: "eax"); return; }
fn main() -> i32<0..0> { rogue_asm(); return 0; }
"#,
        Stage::Verifier,
    );
}
#[test]
fn test_ok_layer3_dynamic_slices_and_str() {
    assert_ok(
        r#"
fn count_bytes(slice: &[u8], msg: str) -> i32<0..65535> {
if msg.len > 0 && slice.len > 0 { return 1; }
return 0;
}
fn main() -> i32<0..65535> {
let buf: [u8; 4] = [0; 4];
return count_bytes(&buf, "hello veto");
}
"#,
    );
}
#[test]
fn test_ok_layer3_first_class_arena_with_bounded_id() {
    let src = r#"
struct AstNode { kind: u8, val: i32<0..1000> }
arena AstArena<AstNode, 256>;
fn main() -> i32<0..255> {
let id: i32<0..255> = AstArena.alloc(AstNode { kind: 1, val: 42 });
return id;
}
"#;
    let c_code =
        compile_source(src, "arena.vt", ".", false).expect("arena with bounded Id must compile");
    assert!(c_code.contains("struct AstArena_Arena"));
    assert!(c_code.contains("AstArena__alloc("));
}
#[test]
fn test_ok_layer3_niche_option_and_result() {
    assert_ok(
        r#"
fn find_byte(flag: bool) -> Option<u8<0..254>> {
if flag { return Some(42); }
return None;
}
fn main() -> i32<-1..254> {
let res: Option<u8<0..254>> = find_byte(true);
return res;
}
"#,
    );
}
#[test]
fn test_ok_layer3_generics_trait_and_comptime() {
    assert_ok(
        r#"
trait Measurable { fn size(&self) -> u32; }
struct RingBuf { head: u8, tail: u8 }
comptime fn calc_mask() -> u32 { return (1 << 8) - 1; }
fn main() -> u32 {
let mask: u32 = comptime calc_mask();
let rb: RingBuf = RingBuf { head: 0, tail: 0 };
if rb.head == 0 { return mask; }
return 0;
}
"#,
    );
}
#[test]
fn test_ok_native_x86_asm_and_test_runner() {
    let asm = compile_to_asm("fn main() -> i32<0..10> { return 7; }", "ok.vt", ".", false).unwrap();
    assert!(asm.contains("movl $7, %eax"));
    let (_, cnt) =
        compile_test_runner("#[test] fn t1() -> i32<0..0> { return 0; }", "t.vt", ".").unwrap();
    assert_eq!(cnt, 1);
}
#[test]
fn test_ok_layer4_x86_64_and_arm64_backends() {
    let src = "fn add_fast(a: i32<0..100>, b: i32<0..100>) -> i32<0..200> { return a + b; }";
    let asm64 = compile_to_asm_arch(src, "arch64.vt", ".", false, "x86_64").unwrap();
    assert!(asm64.contains(".code64"));
    assert!(asm64.contains("addq %rcx, %rax"));
    let arm64 = compile_to_asm_arch(src, "arm64.vt", ".", false, "arm64").unwrap();
    assert!(arm64.contains("add x0, x0, x1"));
}
#[test]
fn test_ok_layer4_modules_namespaces_and_manifest() {
    assert_ok(
        r#"
mod uart {
fn init() -> u8 { return 1; }
}
mod vga {
fn init() -> u8 { return 2; }
}
fn main() -> u16 {
return uart__init() + vga__init();
}
"#,
    );
    let manifest = r#"
name = "veto_kernel"
entry = "nonexistent_fallback.vt"
target = "kernel"
"#;
    let c_out = compile_project_manifest(manifest, ".").unwrap();
    assert!(c_out.contains("multiboot_header"));
}
#[test]
fn test_ok_layer4_smt_reflexivity_solver() {
    let env = std::collections::HashMap::new();
    let rep = vetoc::proofgen::smt_simplify_diff("idx * 2 + 1", "idx * 2 + 1", &env).unwrap();
    assert_eq!(rep.outcome, vetoc::proofgen::Outcome::Proven);
}

#[test]
fn test_err_ensures_postcondition_violated_on_early_return() {
    assert_err_stage(
        r#"
        #[ensures(GdtReady)]
        fn init_gdt() -> () { return; }

        #[ensures(GdtReady)]
        fn broken_boot(fast: bool) -> () {
            if fast {
                return;
            }
            init_gdt();
            return;
        }

        fn main() -> i32<0..0> {
            broken_boot(true);
            return 0;
        }
    "#,
        Stage::Verifier,
    );
}

#[test]
fn test_err_linear_resource_leaked_inside_loop() {
    assert_err_stage(
        r#"
        #[linear]
        struct SpinLockGuard { lock_id: u8 }
        fn acquire_lock(id: u8) -> SpinLockGuard { return SpinLockGuard { lock_id: id }; }

        fn leaky_loop() -> () {
            for i in 0..4 {
                let g: SpinLockGuard = acquire_lock(1);
            }
            return;
        }

        fn main() -> i32<0..0> {
            leaky_loop();
            return 0;
        }
    "#,
        Stage::Verifier,
    );
}

#[test]
fn test_ok_full_64bit_x86_64_and_arm64_control_flow() {
    let src = r#"
        fn sum_to(n: i32<0..20>) -> i32<0..1000> {
            let mut acc: i32<0..1000> = 0;
            let mut i: i32<0..21> = 0;
            while i < n {
                acc = i + 1;
                i += 1;
            }
            return acc;
        }
    "#;
    let asm64 = compile_to_asm_arch(src, "cf64.vt", ".", false, "x86_64").unwrap();
    assert!(asm64.contains("subq $"));
    assert!(asm64.contains(".L64_whead_"));
    assert!(asm64.contains("imulq") || asm64.contains("addq"));

    let arm64 = compile_to_asm_arch(src, "cf_arm64.vt", ".", false, "arm64").unwrap();
    assert!(arm64.contains("cbz x0,"));
    assert!(arm64.contains("stp x29, x30"));
}

#[test]
fn test_err_str_in_arithmetic_blocked() {
    assert_err_stage(
        r#"
        fn main() -> i32<0..100> {
            let x: i32<0..100> = "hello" + 5;
            return x;
        }
        "#,
        Stage::TypeCheck,
    );
}

#[test]
fn s1_pos_01_read_control_registers() {
    assert_ok(
        r#"fn inspect_cpu() -> u32 { let cr0: u32 = read_cr0(); let cr2: u32 = read_cr2(); let cr3: u32 = read_cr3(); let cr4: u32 = read_cr4(); return cr0 ^ cr2 ^ cr3 ^ cr4; } fn main() -> u32 { return inspect_cpu(); }"#,
    );
}

#[test]
fn s1_pos_02_enable_paging_valid_typestate_order() {
    assert_ok(
        r#"fn boot_paging(gdt_addr: u32<4096..65536>, pd_addr: u32<4096..65536>) -> () { lgdt(gdt_addr, 23); write_cr3(pd_addr); write_cr0(0x80000001); invlpg(0x1000); return; } fn main() -> i32<0..0> { boot_paging(4096, 8192); return 0; }"#,
    );
}

#[test]
fn s1_pos_03_rdmsr_wrmsr_with_capability() {
    assert_ok(
        r#"#[msr(0xC0000080..0xC0000080)] fn enable_nx_bit() -> () { let efer: u32 = rdmsr(0xC0000080); wrmsr(0xC0000080, efer | 2048, 0); return; } #[msr(0xC0000080..0xC0000080)] fn main() -> i32<0..0> { enable_nx_bit(); return 0; }"#,
    );
}

#[test]
fn s1_pos_04_msr_range_capability_apic_base() {
    assert_ok(
        r#"#[msr(0x1B..0x1B)] fn read_apic_base() -> u32 { return rdmsr(0x1B); } #[msr(0x1B..0x1B)] fn main() -> u32 { return read_apic_base(); }"#,
    );
}

#[test]
fn s1_pos_05_lgdt_lidt_ltr_valid_sequence() {
    assert_ok(
        r#"fn setup_descriptors(gdt: u32<4096..65536>, idt: u32<4096..65536>) -> () { lgdt(gdt, 47); lidt(idt, 2047); ltr(40); cpu_sti(); return; } fn main() -> i32<0..0> { setup_descriptors(4096, 8192); return 0; }"#,
    );
}

#[test]
fn s1_pos_06_wbinvd_and_rdtsc_intrinsics() {
    assert_ok(
        r#"fn benchmark_cache_flush() -> i64 { let t0: u32 = rdtsc(); wbinvd(); let t1: u32 = rdtsc(); return t1 - t0; } fn main() -> i64 { return benchmark_cache_flush(); }"#,
    );
}

#[test]
fn s1_pos_07_cpuid_all_registers() {
    assert_ok(
        r#"fn detect_vendor() -> u32 { let max_leaf: u32 = cpuid_eax(0); let b: u32 = cpuid_ebx(0); let c: u32 = cpuid_ecx(0); let d: u32 = cpuid_edx(0); return max_leaf ^ b ^ c ^ d; } fn main() -> u32 { return detect_vendor(); }"#,
    );
}

#[test]
fn s1_pos_08_native_x86_asm_emits_cr_msr_cpuid() {
    let src = r#"#[msr(0x1B..0x1B)] fn kernel_hw() -> u64 { lgdt(4096, 23); write_cr3(8192); write_cr0(0x80000001); invlpg(0x2000); wbinvd(); let m: u32 = rdmsr(0x1B); let id: u32 = cpuid_ebx(0); return m + id; }"#;
    let asm = compile_to_asm(src, "s1_asm.vt", ".", true).unwrap();
    assert!(asm.contains("movl %eax, %cr3"));
    assert!(asm.contains("movl %eax, %cr0"));
    assert!(asm.contains("invlpg (%eax)"));
    assert!(asm.contains("wbinvd"));
    assert!(asm.contains("rdmsr"));
    assert!(asm.contains("cpuid"));
}

#[test]
fn s1_pos_09_write_cr0_without_pg_bit_allowed_anytime() {
    assert_ok(
        r#"fn enable_protected_mode_pe_only() -> () { write_cr0(1); return; } fn main() -> i32<0..0> { enable_protected_mode_pe_only(); return 0; }"#,
    );
}

#[test]
fn s1_neg_01_paging_without_gdt_and_cr3_blocked() {
    assert_err_stage(
        r#"fn bad_paging() -> () { write_cr0(0x80000001); return; } fn main() -> i32<0..0> { bad_paging(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s1_neg_02_paging_with_gdt_but_missing_cr3_blocked() {
    assert_err_stage(
        r#"fn bad_paging_no_cr3() -> () { lgdt(4096, 23); write_cr0(0x80000001); return; } fn main() -> i32<0..0> { bad_paging_no_cr3(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s1_neg_03_invlpg_before_paging_enabled_blocked() {
    assert_err_stage(
        r#"fn early_invlpg() -> () { invlpg(0x1000); return; } fn main() -> i32<0..0> { early_invlpg(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s1_neg_04_ltr_before_lgdt_blocked() {
    assert_err_stage(
        r#"fn early_ltr() -> () { ltr(40); return; } fn main() -> i32<0..0> { early_ltr(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s1_neg_05_ltr_unaligned_tss_selector_blocked() {
    assert_err_stage(
        r#"fn bad_tss_sel() -> () { lgdt(4096, 63); ltr(13); return; } fn main() -> i32<0..0> { bad_tss_sel(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s1_neg_06_rdmsr_without_capability_blocked() {
    assert_err_stage(
        r#"fn rogue_msr() -> u32 { return rdmsr(0xC0000080); } fn main() -> u32 { return rogue_msr(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s1_neg_07_wrmsr_out_of_declared_msr_bounds_blocked() {
    assert_err_stage(
        r#"#[msr(0x1B..0x1B)] fn wrong_msr() -> () { wrmsr(0xC0000080, 0, 0); return; } #[msr(0x1B..0x1B)] fn main() -> i32<0..0> { wrong_msr(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s1_neg_08_transitive_msr_capability_leak_blocked() {
    assert_err_stage(
        r#"#[msr(0x1B..0x1B)] fn read_apic() -> u32 { return rdmsr(0x1B); } fn caller_without_cap() -> u32 { return read_apic(); } fn main() -> u32 { return caller_without_cap(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s1_neg_09_lgdt_zero_or_overflow_limit_blocked() {
    assert_err_stage(
        r#"fn bad_gdt_limit() -> () { lgdt(4096, 0); return; } fn main() -> i32<0..0> { bad_gdt_limit(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s2_pos_01_exception_handler_page_fault_with_error_code() {
    let src = r#"#[exception(14)] fn page_fault_handler() -> () { let fault_addr: u32 = read_cr2(); let frame: u32 = read_irq_frame(); return; } fn main() -> i32<0..0> { return 0; }"#;
    let asm = compile_to_asm(src, "pf.vt", ".", true).unwrap();
    assert!(asm.contains("addl $4, %esp"));
    assert!(asm.contains("iret"));
}

#[test]
fn s2_pos_02_exception_handler_div_zero_no_error_code() {
    let src = r#"#[exception(0)] fn div_zero_handler() -> () { let frame: u32 = read_irq_frame(); return; } fn main() -> i32<0..0> { return 0; }"#;
    let asm = compile_to_asm(src, "de.vt", ".", true).unwrap();
    assert!(!asm.contains("addl $4, %esp\n    iret"));
    assert!(asm.contains("iret"));
}

#[test]
fn s2_pos_03_interrupt_reads_irq_frame() {
    assert_ok(
        r#"#[interrupt] fn timer_isr() -> () { let f: u32 = read_irq_frame(); return; } fn main() -> i32<0..0> { return 0; }"#,
    );
}

#[test]
fn s2_pos_04_atomic_cas_and_fetch_add_aligned() {
    assert_ok(
        r#"fn spinlock_try_acquire(lock_addr: u32<4096..65536>) -> i32<0..1> { let ok: i32<0..1> = atomic_cas(4096, 0, 1); return ok; } fn inc_refcount() -> u32 { return atomic_fetch_add(4100, 1); } fn main() -> i32<0..1> { let r: i32<0..1> = spinlock_try_acquire(4096); let old: u32 = inc_refcount(); return r; }"#,
    );
}

#[test]
fn s2_pos_05_atomic_load_and_store() {
    assert_ok(
        r#"fn sync_flag() -> u32 { atomic_store(8192, 42); return atomic_load(8192); } fn main() -> u32 { return sync_flag(); }"#,
    );
}

#[test]
fn s2_pos_06_memory_fences_all_variants() {
    assert_ok(
        r#"fn dma_barrier() -> () { sfence(); lfence(); mfence(); compiler_fence(); return; } fn main() -> i32<0..0> { dma_barrier(); return 0; }"#,
    );
}

#[test]
fn s2_pos_07_per_cpu_read_write_and_swapgs() {
    assert_ok(
        r#"fn switch_cpu_context(tid: u32) -> u32 { swapgs(); per_cpu_write32(0, tid); let cur: u32 = per_cpu_read32(0); swapgs(); return cur; } fn main() -> u32 { return switch_cpu_context(7); }"#,
    );
}

#[test]
fn s2_pos_08_native_asm_emits_lock_cmpxchg_xadd_gs() {
    let src = r#"fn smp_ops() -> u32 { let won: i32<0..1> = atomic_cas(4096, 0, 1); let prev: u32 = atomic_fetch_add(4100, 1); mfence(); per_cpu_write32(16, prev); return per_cpu_read32(16); }"#;
    let asm = compile_to_asm(src, "smp.vt", ".", true).unwrap();
    assert!(asm.contains("lock cmpxchgl"));
    assert!(asm.contains("lock xaddl"));
    assert!(asm.contains("mfence"));
    assert!(asm.contains("%gs:(%eax)"));
}

#[test]
fn s2_pos_09_exception_vector_boundary_31() {
    assert_ok(
        r#"#[exception(31)] fn reserved_exc() -> () { return; } fn main() -> i32<0..0> { return 0; }"#,
    );
}

#[test]
fn s2_neg_01_exception_vector_out_of_range_32_blocked() {
    assert_err_stage(
        r#"#[exception(32)] fn invalid_exc() -> () { return; } fn main() -> i32<0..0> { return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s2_neg_02_read_irq_frame_outside_handler_blocked() {
    assert_err_stage(
        r#"fn normal_fn() -> u32 { return read_irq_frame(); } fn main() -> u32 { return normal_fn(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s2_neg_03_exception_handler_cannot_acquire_lock() {
    assert_err_stage(
        r#"#[locks] fn grab_mutex() -> () { return; } #[exception(14)] fn pf_deadlock() -> () { grab_mutex(); return; } fn main() -> i32<0..0> { return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s2_neg_04_exception_handler_cannot_halt_cpu() {
    assert_err_stage(
        r#"#[exception(13)] fn gp_halt() -> () { cpu_halt(); return; } fn main() -> i32<0..0> { return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s2_neg_05_atomic_unaligned_address_blocked() {
    assert_err_stage(
        r#"fn bad_atomic() -> u32 { return atomic_load(4098); } fn main() -> u32 { return bad_atomic(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s2_neg_06_atomic_null_address_blocked() {
    assert_err_stage(
        r#"fn null_atomic() -> () { atomic_store(0, 1); return; } fn main() -> i32<0..0> { null_atomic(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s2_neg_07_per_cpu_unaligned_offset_blocked() {
    assert_err_stage(
        r#"fn bad_percpu() -> u32 { return per_cpu_read32(3); } fn main() -> u32 { return bad_percpu(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s2_neg_08_per_cpu_offset_out_of_page_blocked() {
    assert_err_stage(
        r#"fn overflow_percpu() -> () { per_cpu_write32(4096, 1); return; } fn main() -> i32<0..0> { overflow_percpu(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s3_pos_01_align_and_linker_section_attributes() {
    let src = r#"#[section(".boot")] #[align(4096)] fn boot_entry() -> i32<0..0> { return 0; } fn main() -> i32<0..0> { return boot_entry(); }"#;
    let c_code = compile_source(src, "sec.vt", ".", true).unwrap();
    assert!(c_code.contains("__attribute__((section(\".boot\")))"));
    assert!(c_code.contains("__attribute__((aligned(4096)))"));
    let asm = compile_to_asm(src, "sec.vt", ".", true).unwrap();
    assert!(asm.contains(".section .boot"));
    assert!(asm.contains(".align 4096"));
}

#[test]
fn s3_pos_02_mmio_16bit_read_write_aligned() {
    assert_ok(
        r#"#[mmio(0xB8000..0xB8FA0)] fn put_vga_word(off: i32<0..999>, cell: u16) -> u16 { let addr: i32<753664..755662> = 0xB8000 + off * 2; mem_write16(addr, cell); return mem_read16(addr); } #[mmio(0xB8000..0xB8FA0)] fn main() -> u16 { return put_vga_word(10, 0x0F41); }"#,
    );
}

#[test]
fn s3_pos_03_dma_buffer_within_single_4kb_page() {
    assert_ok(
        r#"fn setup_rx_ring(buf_addr: i32<4096..4096>, len: i32<64..2048>) -> i32<1..1> { return dma_check_region(buf_addr, len); } fn main() -> i32<1..1> { return setup_rx_ring(4096, 512); }"#,
    );
}

#[test]
fn s3_pos_04_dma_buffer_exact_page_end() {
    assert_ok(
        r#"fn exact_page_dma() -> i32<1..1> { return dma_check_region(0x1000, 4096); } fn main() -> i32<1..1> { return exact_page_dma(); }"#,
    );
}

#[test]
fn s3_pos_05_phys_to_virt_valid_physical_addr() {
    assert_ok(
        r#"fn map_frame(paddr: i64<0..1073741824>) -> i64 { return phys_to_virt(paddr); } fn main() -> i64 { return map_frame(0x100000); }"#,
    );
}

#[test]
fn s3_pos_06_virt_to_phys_higher_half_addr() {
    assert_ok(
        r#"fn unmap_hhdm(vaddr: i64<-140737488355328..-140736414613504>) -> i64 { return virt_to_phys(vaddr); } fn main() -> i64 { return unmap_hhdm(-140737488355328); }"#,
    );
}

#[test]
fn s3_pos_07_native_asm_emits_16bit_mmio() {
    let src = r#"#[mmio(0xB8000..0xB8FA0)] fn vga16() -> u16 { mem_write16(0xB8000, 0x1F56); return mem_read16(0xB8000); }"#;
    let asm = compile_to_asm(src, "vga16.vt", ".", true).unwrap();
    assert!(asm.contains("movw %ax, (%ecx)"));
    assert!(asm.contains("movzwl (%eax), %eax"));
}

#[test]
fn s3_pos_08_align_16_for_simd_and_gdt() {
    assert_ok(
        r#"#[align(16)] fn simd_kernel_task() -> i32<0..0> { return 0; } fn main() -> i32<0..0> { return simd_kernel_task(); }"#,
    );
}

#[test]
fn s3_neg_01_align_non_power_of_two_blocked() {
    assert_err_stage(
        r#"#[align(3000)] fn bad_align() -> i32<0..0> { return 0; } fn main() -> i32<0..0> { return bad_align(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s3_neg_02_align_zero_blocked() {
    assert_err_stage(
        r#"#[align(0)] fn zero_align() -> i32<0..0> { return 0; } fn main() -> i32<0..0> { return zero_align(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s3_neg_03_mmio_16bit_unaligned_address_blocked() {
    assert_err_stage(
        r#"#[mmio(0xB8000..0xB8FA0)] fn bad_mmio16() -> u16 { return mem_read16(0xB8001); } #[mmio(0xB8000..0xB8FA0)] fn main() -> u16 { return bad_mmio16(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s3_neg_04_mmio_16bit_without_capability_blocked() {
    assert_err_stage(
        r#"fn rogue_mmio16() -> () { mem_write16(0xB8000, 1); return; } fn main() -> i32<0..0> { rogue_mmio16(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s3_neg_05_dma_buffer_crossing_4kb_boundary_blocked() {
    assert_err_stage(
        r#"fn bad_dma() -> i32<1..1> { return dma_check_region(0x1F00, 512); } fn main() -> i32<1..1> { return bad_dma(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s3_neg_06_dma_buffer_one_byte_over_page_blocked() {
    assert_err_stage(
        r#"fn off_by_one_dma() -> i32<1..1> { return dma_check_region(0x1000, 4097); } fn main() -> i32<1..1> { return off_by_one_dma(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s3_neg_07_phys_to_virt_non_canonical_phys_blocked() {
    assert_err_stage(
        r#"fn bad_phys() -> i64 { return phys_to_virt(0x0002000000000000); } fn main() -> i64 { return bad_phys(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s3_neg_08_virt_to_phys_user_space_addr_blocked() {
    assert_err_stage(
        r#"fn bad_virt() -> i64 { return virt_to_phys(0x400000); } fn main() -> i64 { return bad_virt(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s3_neg_09_mmio_16bit_out_of_declared_range_blocked() {
    assert_err_stage(
        r#"#[mmio(0xB8000..0xB8100)] fn oob_mmio16() -> u16 { return mem_read16(0xB8200); } #[mmio(0xB8000..0xB8100)] fn main() -> u16 { return oob_mmio16(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s4_pos_01_exclusive_mmio_disjoint_drivers_allowed() {
    assert_ok(
        r#"#[exclusive_mmio] #[mmio(0xB8000..0xB8FA0)] fn vga_drv() -> () { mem_write8(0xB8000, 65); return; } #[exclusive_mmio] #[mmio(0xFEE00000..0xFEE00FFF)] fn lapic_drv() -> () { mem_write32(0xFEE00020, 0); return; } #[mmio(0xB8000..0xB8FA0)] #[mmio(0xFEE00000..0xFEE00FFF)] fn main() -> i32<0..0> { vga_drv(); lapic_drv(); return 0; }"#,
    );
}

#[test]
fn s4_pos_02_exclusive_port_disjoint_drivers_allowed() {
    assert_ok(
        r#"#[exclusive_port] #[port(0x3F8..0x3FF)] fn uart_drv() -> () { port_out8(0x3F8, 65); return; } #[exclusive_port] #[port(0x60..0x64)] fn kbd_drv() -> u8 { return port_in8(0x60); } #[port(0x3F8..0x3FF)] #[port(0x60..0x64)] fn main() -> u8 { uart_drv(); return kbd_drv(); }"#,
    );
}

#[test]
fn s4_pos_03_assert_aligned_page_directory() {
    assert_ok(
        r#"fn load_pml4() -> i32<1..1> { return assert_aligned(0x100000, 4096); } fn main() -> i32<1..1> { return load_pml4(); }"#,
    );
}

#[test]
fn s4_pos_04_bitwise_and_mask_proves_page_offset() {
    assert_ok(
        r#"fn page_offset(raw_addr: i32) -> i32<0..4095> { let off: i32<0..4095> = raw_addr & 4095; return off; } fn main() -> i32<0..4095> { return page_offset(-123456); }"#,
    );
}

#[test]
fn s4_pos_05_bitwise_and_ring_buffer_index() {
    assert_ok(
        r#"fn ring_idx(seq: i32) -> u8 { let buf: [u8; 64] = [0; 64]; let i: i32<0..63> = seq & 63; return buf[i]; } fn main() -> u8 { return ring_idx(99999); }"#,
    );
}

#[test]
fn s4_pos_06_irq_disabled_typestate_critical_section() {
    assert_ok(
        r#"#[requires(IrqDisabled)] #[ensures(IdtReady)] fn update_idt_entry() -> () { lidt(4096, 2047); return; } fn safe_idt_reload() -> () { cpu_cli(); update_idt_entry(); cpu_sti(); return; } fn main() -> i32<0..0> { safe_idt_reload(); return 0; }"#,
    );
}

#[test]
fn s4_pos_07_pure_no_panic_kernel_math() {
    assert_ok(
        r#"#[pure] #[no_panic] fn align_up_4k(addr: u32<0..1000000>) -> u32<0..1004096> { return (addr + 4095) & 0xFFFFF000; } fn main() -> u32<0..1004096> { return align_up_4k(5000); }"#,
    );
}

#[test]
fn s4_pos_08_pure_fn_allows_control_reg_reads() {
    assert_ok(
        r#"#[pure] fn get_fault_addr() -> u32 { return read_cr2(); } fn main() -> u32 { return get_fault_addr(); }"#,
    );
}

#[test]
fn s4_neg_01_exclusive_mmio_overlap_blocked() {
    assert_err_stage(
        r#"#[exclusive_mmio] #[mmio(0xB8000..0xB8FA0)] fn drv_a() -> () { return; } #[exclusive_mmio] #[mmio(0xB8500..0xB8FFF)] fn drv_b() -> () { return; } fn main() -> i32<0..0> { return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s4_neg_02_exclusive_port_overlap_blocked() {
    assert_err_stage(
        r#"#[exclusive_port] #[port(0x3F8..0x3FF)] fn serial_a() -> () { return; } #[exclusive_port] #[port(0x3FA..0x3FA)] fn serial_b() -> () { return; } fn main() -> i32<0..0> { return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s4_neg_03_assert_aligned_unaligned_addr_blocked() {
    assert_err_stage(
        r#"fn bad_cr3() -> i32<1..1> { return assert_aligned(0x100080, 4096); } fn main() -> i32<1..1> { return bad_cr3(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s4_neg_04_assert_aligned_dynamic_unknown_addr_blocked() {
    assert_err_stage(
        r#"fn dyn_cr3(p: u32<4096..8192>) -> i32<1..1> { return assert_aligned(p, 4096); } fn main() -> i32<1..1> { return dyn_cr3(4096); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s4_neg_05_requires_irq_disabled_without_cli_blocked() {
    assert_err_stage(
        r#"#[requires(IrqDisabled)] fn crit_sec() -> () { return; } fn main() -> i32<0..0> { crit_sec(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s4_neg_06_requires_irq_disabled_after_sti_blocked() {
    assert_err_stage(
        r#"#[requires(IrqDisabled)] fn crit_sec() -> () { return; } fn main() -> i32<0..0> { cpu_cli(); lidtr(); cpu_sti(); crit_sec(); return 0; } fn lidtr() -> () { lidt(4096, 2047); return; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s4_neg_07_pure_fn_cannot_write_mmio() {
    assert_err_stage(
        r#"#[pure] #[mmio(0xB8000..0xB8FA0)] fn bad_pure() -> () { mem_write8(0xB8000, 1); return; } #[mmio(0xB8000..0xB8FA0)] fn main() -> i32<0..0> { bad_pure(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s4_neg_08_no_panic_fn_cannot_halt_or_reboot() {
    assert_err_stage(
        r#"#[no_panic] #[port(0x64..0x64)] fn bad_nopanic() -> () { cpu_reboot(); return; } #[port(0x64..0x64)] fn main() -> i32<0..0> { bad_nopanic(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s5_pos_01_naked_fn_attribute_and_keyword() {
    let src = r#"#[naked] fn context_switch() -> () { asm!("movl 4(%esp), %esp"); asm!("ret"); return; } fn main() -> i32<0..0> { return 0; }"#;
    let c_code = compile_source(src, "nk.vt", ".", true).unwrap();
    assert!(c_code.contains("__attribute__((naked))"));
    let asm = compile_to_asm(src, "nk.vt", ".", true).unwrap();
    assert!(!asm.contains("context_switch:\n    pushl %ebp"));
}

#[test]
fn s5_pos_02_naked_keyword_syntax_supported() {
    let src = r#"naked fn raw_stub() -> () { asm!("iret"); return; } fn main() -> i32<0..0> { return 0; }"#;
    let asm = compile_to_asm(src, "nk2.vt", ".", true).unwrap();
    assert!(!asm.contains("raw_stub:\n    pushl %ebp"));
}

#[test]
fn s5_pos_03_native_asm_bitstruct_pack_and_extract() {
    let src = r#"bitstruct Pte: u32 { present: u1, rw: u1, user: u1, avail: u9, frame: u20 } fn get_frame() -> u32 { let p: Pte = Pte { present: 1, rw: 1, user: 0, avail: 5, frame: 1024 }; return p.frame; }"#;
    let asm = compile_to_asm(src, "bs_asm.vt", ".", true).unwrap();
    assert!(asm.contains("shll $12, %eax"));
    assert!(asm.contains("shrl $12, %eax"));
    assert!(asm.contains("andl $1048575, %eax"));
}

#[test]
fn s5_pos_04_x86_64_kernel_emits_multiboot2_header() {
    let src = r#"fn main() -> i32<0..0> { return 0; }"#;
    let asm64 = compile_to_asm_arch(src, "mb2.vt", ".", true, "x86_64").unwrap();
    assert!(asm64.contains(".section .multiboot2"));
    assert!(asm64.contains("0xE85250D6"));
}

#[test]
fn s5_pos_05_naked_fn_allows_cli_sti_hlt_swapgs() {
    assert_ok(
        r#"#[naked] fn idle_loop() -> () { cpu_cli(); cpu_halt(); return; } fn main() -> i32<0..0> { return 0; }"#,
    );
}

#[test]
fn s5_pos_06_bitstruct_u8_register_native_asm() {
    let src = r#"bitstruct StatusReg: u8 { busy: u1, ready: u1, err: u1, code: u5 } fn read_code() -> u8 { let s: StatusReg = StatusReg { busy: 0, ready: 1, err: 0, code: 19 }; return s.code; }"#;
    let asm = compile_to_asm(src, "bs8.vt", ".", false).unwrap();
    assert!(asm.contains("shll $3, %eax"));
    assert!(asm.contains("shrl $3, %eax"));
}

#[test]
fn s5_pos_07_x86_64_method_call_compilation() {
    let src = r#"struct Counter { val: i32<0..100> } impl Counter { fn get(&self) -> i32<0..100> { return self.val; } } fn run() -> i32<0..100> { let c: Counter = Counter { val: 7 }; return c.get(); }"#;
    let asm64 = compile_to_asm_arch(src, "m64.vt", ".", false, "x86_64").unwrap();
    assert!(asm64.contains("call __METHOD__get"));
}

#[test]
fn s5_pos_08_naked_with_section_and_align() {
    let src = r#"#[naked] #[section(".trampoline")] #[align(16)] fn ap_trampoline() -> () { asm!("cli"); asm!("hlt"); return; } fn main() -> i32<0..0> { return 0; }"#;
    let asm = compile_to_asm(src, "tramp.vt", ".", true).unwrap();
    assert!(asm.contains(".section .trampoline"));
    assert!(asm.contains(".align 16"));
}

#[test]
fn s5_neg_01_naked_fn_forbids_high_level_call() {
    assert_err_stage(
        r#"fn helper() -> i32<0..0> { return 0; } #[naked] fn bad_naked() -> () { helper(); return; } fn main() -> i32<0..0> { return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s5_neg_02_naked_fn_forbids_mmio_call() {
    assert_err_stage(
        r#"#[naked] #[mmio(0xB8000..0xB8FA0)] fn bad_naked_mmio() -> () { mem_write8(0xB8000, 1); return; } fn main() -> i32<0..0> { return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s5_neg_03_naked_fn_clobbering_esp_blocked() {
    assert_err_stage(
        r#"#[naked] fn bad_clobber() -> () { asm!("nop", clobbers: "esp"); return; } fn main() -> i32<0..0> { return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s5_neg_04_bitstruct_exceeding_u8_width_blocked() {
    assert_err_stage(
        r#"bitstruct BadReg: u8 { a: u5, b: u4 } fn main() -> i32<0..0> { return 0; }"#,
        Stage::Parser,
    );
}

#[test]
fn s5_neg_05_bitstruct_exceeding_u16_width_blocked() {
    assert_err_stage(
        r#"bitstruct BadReg16: u16 { a: u10, b: u8 } fn main() -> i32<0..0> { return 0; }"#,
        Stage::Parser,
    );
}

#[test]
fn s5_neg_06_bitstruct_exceeding_u32_width_blocked() {
    assert_err_stage(
        r#"bitstruct BadReg32: u32 { a: u20, b: u13 } fn main() -> i32<0..0> { return 0; }"#,
        Stage::Parser,
    );
}

#[test]
fn s5_neg_07_bitstruct_field_value_overflow_blocked() {
    assert_err_stage(
        r#"bitstruct Reg: u8 { flag: u1, mode: u3 } fn main() -> i32<0..0> { let r: Reg = Reg { flag: 1, mode: 9 }; return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s5_neg_08_naked_fn_forbids_port_out() {
    assert_err_stage(
        r#"#[naked] #[port(0x80..0x80)] fn bad_naked_port() -> () { port_out8(0x80, 0); return; } fn main() -> i32<0..0> { return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s6_pos_01_serial_com1_init_and_print() {
    assert_ok(
        r#"#[port(0x3F8..0x3FD)] fn boot_log() -> () { serial_init(); serial_write_byte(86); serial_print("VETO 0.5.0 Ring-0 Ready\n"); return; } #[port(0x3F8..0x3FD)] fn main() -> i32<0..0> { boot_log(); return 0; }"#,
    );
}

#[test]
fn s6_pos_02_serial_native_asm_emits_com1_outb() {
    let src = r#"#[port(0x3F8..0x3FD)] fn putc() -> () { serial_write_byte(65); return; }"#;
    let asm = compile_to_asm(src, "com1.vt", ".", true).unwrap();
    assert!(asm.contains("0x3F8"));
    assert!(asm.contains("outb %al, %dx"));
}

#[test]
fn s6_pos_03_pci_read32_vendor_device_id() {
    assert_ok(
        r#"#[port(0xCF8..0xCFF)] fn read_pci_id(bus: u8, slot: u8<0..31>, func: u8<0..7>) -> u32 { return pci_read32(bus, slot, func, 0); } #[port(0xCF8..0xCFF)] fn main() -> u32 { return read_pci_id(0, 3, 0); }"#,
    );
}

#[test]
fn s6_pos_04_pci_write32_command_register() {
    assert_ok(
        r#"#[port(0xCF8..0xCFF)] fn enable_pci_bus_master() -> () { let cmd: u32 = pci_read32(0, 2, 0, 4); pci_write32(0, 2, 0, 4, cmd | 4); return; } #[port(0xCF8..0xCFF)] fn main() -> i32<0..0> { enable_pci_bus_master(); return 0; }"#,
    );
}

#[test]
fn s6_pos_05_kernel_panic_allowed_in_regular_kernel_fn() {
    let src = r#"fn assert_hw(ok: bool) -> () { if !ok { kernel_panic(0xDEAD); } return; } fn main() -> i32<0..0> { assert_hw(true); return 0; }"#;
    let asm = compile_to_asm(src, "panic.vt", ".", true).unwrap();
    assert!(asm.contains("cli"));
    assert!(asm.contains("hlt"));
}

#[test]
fn s6_pos_06_generate_proof_map_json_report() {
    let src = r#"bitstruct Reg: u8 { en: u1, pad: u7 } #[mmio(0xB8000..0xB8FA0)] #[port(0x3F8..0x3FD)] #[ensures(IdtReady)] fn init() -> () { serial_init(); idt_init(); return; } #[mmio(0xB8000..0xB8FA0)] #[port(0x3F8..0x3FD)] fn main() -> i32<0..0> { init(); return 0; }"#;
    let json = vetoc::compiler::generate_proof_map(src, "map.vt", ".", true).unwrap();
    assert!(json.contains("\"veto_version\":\"0.5.0\""));
    assert!(json.contains("\"runtime_bounds_checks\":0"));
    assert!(json.contains("\"bitstructs\":1"));
}

#[test]
fn s6_pos_07_pci_max_valid_coordinates() {
    assert_ok(
        r#"#[port(0xCF8..0xCFF)] fn pci_max() -> u32 { return pci_read32(255, 31, 7, 252); } #[port(0xCF8..0xCFF)] fn main() -> u32 { return pci_max(); }"#,
    );
}

#[test]
fn s6_pos_08_full_ring0_microkernel_boot_pipeline() {
    assert_ok(
        r#"#[msr(0xC0000080..0xC0000080)] #[port(0x3F8..0x3FD)] #[mmio(0xB8000..0xB8FA0)] fn kernel_main() -> i32<0..0> { cpu_cli(); serial_init(); serial_print("Booting VETO 0.5.0\n"); lgdt(4096, 23); lidt(8192, 2047); write_cr3(16384); write_cr0(0x80000001); invlpg(0x1000); mem_write16(0xB8000, 0x0F4B); cpu_sti(); return 0; } #[msr(0xC0000080..0xC0000080)] #[port(0x3F8..0x3FD)] #[mmio(0xB8000..0xB8FA0)] fn main() -> i32<0..0> { return kernel_main(); }"#,
    );
}

#[test]
fn s6_neg_01_serial_init_without_com1_port_cap_blocked() {
    assert_err_stage(
        r#"fn bad_serial() -> () { serial_init(); return; } fn main() -> i32<0..0> { bad_serial(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s6_neg_02_serial_print_partial_port_cap_blocked() {
    assert_err_stage(
        r#"#[port(0x3F8..0x3FA)] fn partial_serial() -> () { serial_print("hi"); return; } #[port(0x3F8..0x3FA)] fn main() -> i32<0..0> { partial_serial(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s6_neg_03_pci_read_without_cf8_cff_cap_blocked() {
    assert_err_stage(
        r#"fn rogue_pci() -> u32 { return pci_read32(0, 0, 0, 0); } fn main() -> u32 { return rogue_pci(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s6_neg_04_pci_slot_out_of_range_32_blocked() {
    assert_err_stage(
        r#"#[port(0xCF8..0xCFF)] fn bad_slot() -> u32 { return pci_read32(0, 32, 0, 0); } #[port(0xCF8..0xCFF)] fn main() -> u32 { return bad_slot(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s6_neg_05_pci_func_out_of_range_8_blocked() {
    assert_err_stage(
        r#"#[port(0xCF8..0xCFF)] fn bad_func() -> u32 { return pci_read32(0, 0, 8, 0); } #[port(0xCF8..0xCFF)] fn main() -> u32 { return bad_func(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s6_neg_06_pci_unaligned_register_offset_blocked() {
    assert_err_stage(
        r#"#[port(0xCF8..0xCFF)] fn unaligned_pci() -> u32 { return pci_read32(0, 0, 0, 3); } #[port(0xCF8..0xCFF)] fn main() -> u32 { return unaligned_pci(); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s6_neg_07_kernel_panic_inside_no_panic_fn_blocked() {
    assert_err_stage(
        r#"#[no_panic] fn must_not_panic() -> () { kernel_panic(1); return; } fn main() -> i32<0..0> { must_not_panic(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s6_neg_08_kernel_panic_inside_pure_fn_blocked() {
    assert_err_stage(
        r#"#[pure] fn pure_cannot_panic() -> () { kernel_panic(2); return; } fn main() -> i32<0..0> { pure_cannot_panic(); return 0; }"#,
        Stage::Verifier,
    );
}

#[test]
fn s6_neg_09_partial_branch_paging_setup_blocked() {
    assert_err_stage(
        r#"fn boot(cond: i32) -> i32 {
            if cond == 1 {
                lgdt(0x1000, 0x1F);
                write_cr3(0x1000);
            } else {
                let x: i32 = 1;
            }
            write_cr0(0x80000001);
            return 0;
        }
        fn main() -> i32 { return boot(1); }"#,
        Stage::Verifier,
    );
}

#[test]
fn s6_neg_10_if_without_else_paging_setup_blocked() {
    assert_err_stage(
        r#"fn boot(cond: i32) -> i32 {
            if cond == 1 {
                lgdt(0x1000, 0x1F);
                write_cr3(0x1000);
            }
            write_cr0(0x80000001);
            return 0;
        }
        fn main() -> i32 { return boot(1); }"#,
        Stage::Verifier,
    );
}
