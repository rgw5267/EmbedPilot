//! ELF/DWARF fixture tests: symbols, line mapping, variable evaluation, CFI
//! unwind, flash comparison, no-debug-line fallback and truncation robustness.

use std::fs;
use std::path::{Path, PathBuf};

use ep_core::{CoreRegisters, ErrorInfo};
use ep_target::{load_elf_file, parse_elf_bytes, VariableReadContext, MAX_STACK_FRAMES};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

const RAM_BASE: u32 = 0x2000_0000;

struct Ram {
    base: u32,
    data: Vec<u8>,
}

impl Ram {
    fn new(base: u32, len: usize) -> Self {
        Self {
            base,
            data: vec![0u8; len],
        }
    }

    fn read(&self, address: u32, length: usize) -> Result<Vec<u8>, ErrorInfo> {
        let start = address
            .checked_sub(self.base)
            .ok_or_else(|| ErrorInfo::memory_out_of_range(address, length, "below RAM"))?
            as usize;
        let end = start
            .checked_add(length)
            .ok_or_else(|| ErrorInfo::memory_out_of_range(address, length, "overflow"))?;
        if end > self.data.len() {
            return Err(ErrorInfo::memory_out_of_range(address, length, "past RAM"));
        }
        Ok(self.data[start..end].to_vec())
    }

    fn write_u32(&mut self, address: u32, value: u32) {
        let start = (address - self.base) as usize;
        self.data[start..start + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn write_u16(&mut self, address: u32, value: u16) {
        let start = (address - self.base) as usize;
        self.data[start..start + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn write_u8(&mut self, address: u32, value: u8) {
        let start = (address - self.base) as usize;
        self.data[start] = value;
    }
}

fn symbol_address(elf: &ep_target::LoadedElf, name: &str) -> u32 {
    elf.find_symbol(name)
        .unwrap_or_else(|| panic!("fixture ELF missing symbol `{name}`"))
        .address
        & !1
}

#[test]
fn elf_symbols_and_line_mapping_round_trip() {
    let elf = load_elf_file(&fixture("m2_dwarf_fixture.axf")).unwrap();
    assert!(!elf.symbols().is_empty());
    assert!(elf.image_info().sha256.is_some());

    for (name, min_line, max_line) in [
        ("helper_compute", 24, 30),
        ("unwind_mid", 32, 36),
        ("trigger_hardfault", 38, 54),
        ("main", 56, 72),
    ] {
        let sym = elf
            .find_symbol(name)
            .unwrap_or_else(|| panic!("missing symbol {name}"));
        assert!(sym.address != 0, "symbol {name} has zero address");
        let res = elf.resolve_address(sym.address & !1);
        assert!(
            res.line_info_available,
            "{name} must have DWARF line info: {:?}",
            res.warnings
        );
        assert_eq!(res.function.as_deref(), Some(name));
        assert_eq!(res.symbol_offset, 0, "{name} offset");
        let loc = res.location.as_ref().expect("source location");
        assert!(
            loc.file.ends_with("main.c") || loc.basename == "main.c",
            "unexpected file: {}",
            loc.file
        );
        assert!(
            (min_line..=max_line).contains(&loc.line),
            "{name} mapped to unexpected line {} (expected {min_line}..={max_line})",
            loc.line
        );
        assert!(res
            .location
            .as_ref()
            .is_some_and(|loc| loc.inline_frames.is_empty()));
    }

    // Address inside a function resolves back to that function with a non-zero offset.
    let helper = symbol_address(&elf, "helper_compute");
    let res = elf.resolve_address(helper + 6);
    assert_eq!(res.function.as_deref(), Some("helper_compute"));
    assert_eq!(res.symbol_offset, 6);
    assert!(res.location.is_some());

    // Existing public symbol query helper method.
    let sym = elf.find_symbol("main").unwrap();
    assert!(sym.size > 0);
    assert!(elf.find_symbol("does_not_exist").is_none());
}

#[test]
fn dwarf_global_variable_reading_formatting_and_errors() {
    let elf = load_elf_file(&fixture("m2_dwarf_fixture.axf")).unwrap();
    let pc = symbol_address(&elf, "main");
    let array_addr = symbol_address(&elf, "g_array");
    let config_addr = symbol_address(&elf, "g_boot_config");
    let counter_addr = symbol_address(&elf, "g_counter");
    let ptr_addr = symbol_address(&elf, "g_counter_ptr");
    let mode_addr = symbol_address(&elf, "g_mode");

    let mut ram = Ram::new(0x2000_0000, 0x1000);
    for (idx, value) in [10u32, 20, 30, 40].iter().enumerate() {
        ram.write_u32(array_addr + (idx as u32) * 4, *value);
    }
    ram.write_u32(config_addr, 5000);
    ram.write_u32(config_addr + 4, 3);
    ram.write_u8(config_addr + 8, 1);
    ram.write_u8(config_addr + 9, 2);
    ram.write_u16(config_addr + 10, 0x00A5);
    ram.write_u32(counter_addr, 42);
    ram.write_u32(ptr_addr, counter_addr);
    ram.write_u32(mode_addr, 2);

    let mut read = |addr: u32, len: usize| ram.read(addr, len);
    let mut ctx = VariableReadContext {
        pc,
        sp: 0x2000_0F00,
        frame_pointer: 0,
        registers: None,
        cfa: None,
        depth: 3,
        read_memory: &mut read,
    };

    // Struct with u32/u8/u16 fields.
    let config = elf.read_variable("g_boot_config", &mut ctx).unwrap();
    assert_eq!(config.kind, "struct");
    assert!(!config.optimized_out);
    assert!(config.read_error.is_none());
    assert!(!config.truncated);
    assert_eq!(config.fields.len(), 5);
    let field = |name: &str| {
        config
            .fields
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("missing field {name} in {config:?}"))
    };
    assert_eq!(field("timeout_ms").unsigned, Some(5000));
    assert_eq!(field("retry_count").unsigned, Some(3));
    assert_eq!(field("enable").unsigned, Some(1));
    assert_eq!(field("mode").unsigned, Some(2));
    assert_eq!(field("flags").unsigned, Some(0x00A5));

    // Array of 4 u32.
    let array = elf.read_variable("g_array", &mut ctx).unwrap();
    assert_eq!(array.kind, "array");
    assert_eq!(array.length, Some(4));
    assert_eq!(array.fields.len(), 4);
    let values: Vec<_> = array.fields.iter().map(|f| f.unsigned).collect();
    assert_eq!(values, vec![Some(10), Some(20), Some(30), Some(40)]);
    assert!(!array.truncated);

    // Signed int.
    let counter = elf.read_variable("g_counter", &mut ctx).unwrap();
    assert_eq!(counter.signed, Some(42));
    assert!(counter.value.as_deref().unwrap_or("").contains("42"));

    // Pointer with dereferenced target.
    let ptr = elf.read_variable("g_counter_ptr", &mut ctx).unwrap();
    assert_eq!(ptr.kind, "pointer");
    assert_eq!(ptr.unsigned, Some(u64::from(counter_addr)));
    let target = ptr.pointer_target.as_ref().expect("pointer target");
    assert_eq!(target.signed, Some(42));

    // Enum name resolved from DWARF enumerators.
    let mode = elf.read_variable("g_mode", &mut ctx).unwrap();
    assert_eq!(mode.kind, "enum");
    assert_eq!(mode.unsigned, Some(2));
    assert_eq!(mode.enum_name.as_deref(), Some("MODE_FAULT"));

    // Depth 0/1 truncation for composite values.
    let mut read = |addr: u32, len: usize| ram.read(addr, len);
    let mut shallow = VariableReadContext {
        pc,
        sp: 0x2000_0F00,
        frame_pointer: 0,
        registers: None,
        cfa: None,
        depth: 0,
        read_memory: &mut read,
    };
    let truncated = elf.read_variable("g_boot_config", &mut shallow).unwrap();
    assert!(truncated.truncated);
    assert!(truncated.fields.is_empty());

    // Unknown variable -> SYMBOL_NOT_FOUND.
    let mut read = |addr: u32, len: usize| ram.read(addr, len);
    let mut missing_ctx = VariableReadContext {
        pc,
        sp: 0x2000_0F00,
        frame_pointer: 0,
        registers: None,
        cfa: None,
        depth: 3,
        read_memory: &mut read,
    };
    let err = elf
        .read_variable("g_no_such_variable", &mut missing_ctx)
        .unwrap_err();
    assert_eq!(err.code, ep_core::codes::SYMBOL_NOT_FOUND);

    // Memory read failure is surfaced explicitly via read_error, never panic.
    let mut failing = |_addr: u32, len: usize| -> Result<Vec<u8>, ErrorInfo> {
        Err(ErrorInfo::memory_out_of_range(0, len, "test failure"))
    };
    let mut fail_ctx = VariableReadContext {
        pc,
        sp: 0x2000_0F00,
        frame_pointer: 0,
        registers: None,
        cfa: None,
        depth: 3,
        read_memory: &mut failing,
    };
    let failed = elf.read_variable("g_boot_config", &mut fail_ctx).unwrap();
    assert!(
        failed.read_error.is_some(),
        "expected read_error in {failed:?}"
    );
    assert!(!failed.optimized_out);
}

#[test]
fn ac5_axf_without_debug_line_falls_back_to_symtab() {
    let elf = load_elf_file(&fixture("gd32f303ve_led120_ac5_nodwarf.axf")).unwrap();
    assert!(elf.symbols().iter().any(|s| s.name == "main"));
    let main = elf.find_symbol("main").unwrap();
    let res = elf.resolve_address(main.address & !1);
    assert!(!res.line_info_available);
    assert!(res.location.is_none());
    assert_eq!(res.function.as_deref(), Some("main"));
    assert_eq!(res.symbol.as_ref().map(|s| s.name.as_str()), Some("main"));
    assert!(
        res.warnings
            .iter()
            .any(|w| w.contains("DWARF_LINE_INFO_MISSING")),
        "expected DWARF_LINE_INFO_MISSING warning, got {:?}",
        res.warnings
    );

    // Variable reading falls back to symtab bytes without panicking.
    let mut read =
        |_addr: u32, len: usize| -> Result<Vec<u8>, ErrorInfo> { Ok(vec![0u8; len.min(64)]) };
    let mut ctx = VariableReadContext {
        pc: main.address & !1,
        sp: 0x2000_0F00,
        frame_pointer: 0,
        registers: None,
        cfa: None,
        depth: 3,
        read_memory: &mut read,
    };
    let value = elf.read_variable("main", &mut ctx).unwrap();
    assert!(value.read_error.is_none() || value.raw_hex.is_some());
}

#[test]
fn cfi_unwind_walks_two_frames_from_unwind_mid_to_main() {
    let elf = load_elf_file(&fixture("m2_dwarf_fixture.axf")).unwrap();
    let unwind_mid = symbol_address(&elf, "unwind_mid");
    let main = symbol_address(&elf, "main");

    // Both functions have a prologue `push {r7, lr}; sub sp, #8` (4 bytes),
    // where SP = S, CFA = S + 16 and the saved LR is at CFA - 4 = S + 12.
    let pc0 = unwind_mid + 4;
    let sp0 = 0x2000_0F00u32;
    let mut ram = Ram::new(RAM_BASE, 0x2000);
    // unwind_mid saved LR -> return into main after its prologue.
    ram.write_u32(sp0 + 12, (main + 4) | 1);
    // main saved LR = 0 so unwinding terminates after the second frame.

    let mut regs = [None; 16];
    regs[7] = Some(sp0);
    regs[13] = Some(sp0);
    regs[14] = Some((main + 4) | 1);
    regs[15] = Some(pc0);

    let mut read = |addr: u32, len: usize| ram.read(addr, len);
    let trace = elf.unwind_from_registers(&regs, &mut read);

    assert!(
        trace.frames.len() >= 2,
        "expected at least 2 frames, got {trace:?}"
    );
    assert!(!trace.truncated);
    assert_eq!(trace.method, "cfi");
    assert_eq!(trace.confidence, "high");
    assert!(trace.warnings.is_empty(), "warnings: {:?}", trace.warnings);

    let f0 = &trace.frames[0];
    assert_eq!(f0.pc, pc0);
    assert_eq!(f0.function.as_deref(), Some("unwind_mid"));
    assert_eq!(f0.method, "cfi");
    assert_eq!(f0.confidence, "high");
    assert!(f0.location.is_some());

    let f1 = &trace.frames[1];
    assert_eq!(f1.pc, main + 4);
    assert_eq!(f1.function.as_deref(), Some("main"));
    assert_eq!(f1.sp, Some(sp0 + 16));
    assert_eq!(f1.method, "cfi");
    assert!(f1.location.is_some());
}

#[test]
fn fp_heuristic_fallback_and_max_frames_bound() {
    let elf = load_elf_file(&fixture("m2_dwarf_fixture.axf")).unwrap();
    let main = symbol_address(&elf, "main");

    // Unknown PC (no FDE) forces CFI to fail; r7 chain yields a low-confidence frame.
    let fp0 = 0x2000_0E00u32;
    let mut ram = Ram::new(RAM_BASE, 0x2000);
    ram.write_u32(fp0, fnv(fp0)); // next_fp (invalid jump, stops after one frame)
    ram.write_u32(fp0 + 4, (main + 4) | 1);

    let mut regs = [None; 16];
    regs[7] = Some(fp0);
    regs[13] = Some(fp0);
    regs[15] = Some(0x0800_F000);

    let mut read = |addr: u32, len: usize| ram.read(addr, len);
    let trace = elf.unwind_from_registers(&regs, &mut read);
    assert_eq!(trace.frames.len(), 2, "trace={trace:?}");
    assert_eq!(trace.method, "mixed");
    assert_eq!(trace.confidence, "low");
    assert!(trace
        .warnings
        .iter()
        .any(|w| w.contains("FP_HEURISTIC_UNWIND")));
    let heuristic = &trace.frames[1];
    assert_eq!(heuristic.method, "fp_heuristic");
    assert_eq!(heuristic.confidence, "low");
    assert_eq!(heuristic.function.as_deref(), Some("main"));

    // Long FP chain hits the MAX_STACK_FRAMES bound and marks truncation.
    let chain_base = 0x2000_0000u32;
    let mut ram = Ram::new(RAM_BASE, 0x2000);
    for i in 0..40u32 {
        let fp = chain_base + i * 16;
        let next = if i == 39 { 0 } else { fp + 16 };
        ram.write_u32(fp, next);
        ram.write_u32(fp + 4, (main + 4) | 1);
    }
    let mut regs = [None; 16];
    regs[7] = Some(chain_base);
    regs[13] = Some(chain_base);
    regs[15] = Some(0x0800_F000);
    let mut read = |addr: u32, len: usize| ram.read(addr, len);
    let trace = elf.unwind_from_registers(&regs, &mut read);
    assert_eq!(trace.frames.len(), MAX_STACK_FRAMES);
    assert!(
        trace.truncated,
        "expected truncated flag when hitting frame limit"
    );
}

fn fnv(value: u32) -> u32 {
    // A non-zero, non-aligned-ish sentinel that breaks a frame-pointer chain.
    value.wrapping_mul(2654435761) | 1
}

#[test]
fn compare_flash_reports_match_and_first_mismatch() {
    let elf = load_elf_file(&fixture("m2_dwarf_fixture.axf")).unwrap();
    let flash_base = 0x0800_0000u32;
    let flash_size = 0x80000usize;
    let mut flash = vec![0u8; flash_size];
    for seg in elf.flash_segments() {
        let start = (seg.address - flash_base) as usize;
        flash[start..start + seg.data.len()].copy_from_slice(&seg.data);
    }
    let read_flash = |flash: &[u8], addr: u32, len: usize| -> Result<Vec<u8>, ErrorInfo> {
        let start = addr
            .checked_sub(flash_base)
            .ok_or_else(|| ErrorInfo::memory_out_of_range(addr, len, "flash"))?
            as usize;
        let end = start + len;
        if end > flash.len() {
            return Err(ErrorInfo::memory_out_of_range(addr, len, "flash"));
        }
        Ok(flash[start..end].to_vec())
    };
    let report = {
        let mut read = |addr: u32, len: usize| read_flash(&flash, addr, len);
        elf.compare_flash(flash_base, flash_size as u32, &mut read)
            .unwrap()
    };
    assert!(report.elf_matches_target, "report={report:?}");
    assert_eq!(report.mismatches_count, 0);
    assert!(report.first_mismatch.is_none());
    assert!(report.compared_bytes > 0);

    // Corrupt one byte inside the first loadable segment.
    let first_seg = &elf.flash_segments()[0];
    let corrupt_addr = first_seg.address + first_seg.data.len() as u32 - 1;
    flash[(corrupt_addr - flash_base) as usize] ^= 0xFF;
    let mismatch = {
        let mut read = |addr: u32, len: usize| read_flash(&flash, addr, len);
        elf.compare_flash(flash_base, flash_size as u32, &mut read)
            .unwrap()
    };
    assert!(!mismatch.elf_matches_target);
    assert_eq!(mismatch.mismatches_count, 1);
    let first = mismatch.first_mismatch.expect("first mismatch");
    assert_eq!(first.address, corrupt_addr);
    assert!(first.expected_hex != first.actual_hex);
}

#[test]
fn truncated_and_corrupted_elf_never_panics() {
    let bytes = fs::read(fixture("m2_dwarf_fixture.axf")).unwrap();
    let total = bytes.len();
    for len in [0usize, 1, 4, 16, 64, 256, 1024, total / 2, total - 1] {
        let _ = parse_elf_bytes(bytes[..len].to_vec(), PathBuf::from("truncated.axf"));
    }

    // Corrupt .debug_info and .debug_line contents if object can locate them.
    let mut corrupted = bytes.clone();
    let mut corrupted_sections = 0usize;
    use object::{Object, ObjectSection};
    let bytes_slice: &[u8] = &bytes;
    if let Ok(obj) = object::File::parse(bytes_slice) {
        for name in [
            ".debug_info",
            ".debug_line",
            ".debug_frame",
            ".debug_abbrev",
        ] {
            if let Some(section) = obj.section_by_name(name) {
                let data = section.data().unwrap_or(&[]);
                if !data.is_empty() {
                    let offset = data.as_ptr() as usize - bytes.as_ptr() as usize;
                    if offset + data.len() <= corrupted.len() {
                        for b in corrupted[offset..offset + data.len()].iter_mut() {
                            *b = 0xCC;
                        }
                        corrupted_sections += 1;
                    }
                }
            }
        }
    }
    assert!(
        corrupted_sections > 0,
        "expected to locate DWARF sections in fixture ELF"
    );
    if let Ok(elf) = parse_elf_bytes(corrupted, PathBuf::from("corrupted.axf")) {
        // Symbol table remains usable; resolving/reading must not panic.
        let _ = elf.resolve_address(0x0800_0000);
        let _ = elf.unwind_core(
            &CoreRegisters {
                pc: 0x0800_0214,
                sp: 0x2000_0F00,
                lr: 0,
                xpsr: 0,
                msp: 0x2000_0F00,
                psp: 0,
                r0: 0,
                r1: 0,
                r2: 0,
                r3: 0,
                r4: 0,
                r5: 0,
                r6: 0,
                r7: 0,
                r8: 0,
                r9: 0,
                r10: 0,
                r11: 0,
                r12: 0,
                primask: 0,
                basepri: 0,
                faultmask: 0,
                control: 0,
            },
            &mut |_a, _l| Ok(Vec::new()),
        );
        let _ = elf.list_local_variables(0x0800_0214);
    }

    // Random garbage is rejected as INVALID_FIRMWARE (exit 2).
    let err = parse_elf_bytes(b"not an elf at all".to_vec(), PathBuf::from("bad.elf")).unwrap_err();
    assert_eq!(err.code, ep_core::codes::INVALID_FIRMWARE);
    assert_eq!(err.exit_code().as_i32(), 2);
}
