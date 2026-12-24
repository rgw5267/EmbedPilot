//! M3 ELF/DWARF sample target resolution + `m3_fixture.axf` fixture verification.

use std::path::PathBuf;

use ep_target::{decode_sample_scalar, load_elf_file, SampleTypeKind};

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

#[test]
fn m3_fixture_resolves_scalars_and_struct_field_paths() {
    let elf = load_elf_file(&fixture_path("m3_fixture.axf")).unwrap();

    let wave = elf.resolve_sample_target("g_wave").unwrap();
    assert_eq!(wave.name, "g_wave");
    assert_eq!(wave.byte_size, 4);
    assert_eq!(wave.type_kind, SampleTypeKind::IntSigned);
    assert!(wave.address >= 0x2000_0000 && wave.address < 0x2001_0000);

    let tick = elf.resolve_sample_target("g_tick_count").unwrap();
    assert_eq!(tick.byte_size, 4);
    assert_eq!(tick.type_kind, SampleTypeKind::IntUnsigned);

    let cb = elf.resolve_sample_target("g_rtt_cb").unwrap();
    assert_eq!(cb.address % 4, 0);

    let timeout = elf
        .resolve_sample_target("g_boot_config.timeout_ms")
        .unwrap();
    assert_eq!(
        timeout.address,
        elf.find_symbol("g_boot_config").unwrap().address
    );
    assert_eq!(timeout.type_kind, SampleTypeKind::IntUnsigned);

    let retries = elf
        .resolve_sample_target("g_boot_config.retry_count")
        .unwrap();
    assert_eq!(
        retries.address,
        elf.find_symbol("g_boot_config").unwrap().address + 4
    );
    assert_eq!(
        retries.field_path.as_deref(),
        Some("g_boot_config.retry_count")
    );

    assert_eq!(
        decode_sample_scalar(SampleTypeKind::IntSigned, &(-500i32).to_le_bytes()).as_deref(),
        Some("-500")
    );
    assert_eq!(
        decode_sample_scalar(SampleTypeKind::IntUnsigned, &120u32.to_le_bytes()).as_deref(),
        Some("120")
    );
    assert_eq!(
        decode_sample_scalar(SampleTypeKind::Float, &1.5f32.to_le_bytes()).as_deref(),
        Some("1.5")
    );

    let err = elf
        .resolve_sample_target("definitely_missing_var_xyz")
        .unwrap_err();
    assert_eq!(err.code, "SYMBOL_NOT_FOUND");

    let bad_field = elf
        .resolve_sample_target("g_boot_config.nonexistent_field")
        .unwrap_err();
    assert_eq!(bad_field.code, "SYMBOL_NOT_FOUND");
}

#[test]
fn m3_fixture_binary_vector_table_and_layout() {
    let bin = std::fs::read(fixture_path("m3_fixture.bin")).unwrap();
    assert!(bin.len() > 1024);
    let msp = u32::from_le_bytes([bin[0], bin[1], bin[2], bin[3]]);
    let reset = u32::from_le_bytes([bin[4], bin[5], bin[6], bin[7]]);
    assert_eq!(msp, 0x2001_0000);
    assert_eq!(reset & 1, 1, "Reset vector Thumb bit set");
    assert!((0x0800_0001..0x0808_0000).contains(&reset));
}
