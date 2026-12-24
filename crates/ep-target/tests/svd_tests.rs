//! Real GD32F30x SVD, PDSC exact-part mapping, `derivedFrom` flattening,
//! enum decoding and robustness tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ep_core::codes;
use ep_target::{
    decode_register, find_peripheral, find_register, list_peripherals, load_svd_file,
    lookup_address, parse_svd_bytes, parse_svd_str, resolve_svd_path, PdscIndex,
};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

#[test]
fn real_gd32f30x_svd_parses_and_decodes_gpio() {
    let path = fixture("GD32F30x_HD.svd");
    let raw = fs::read(&path).unwrap();
    // The real vendor file starts with leading spaces before the XML declaration.
    assert!(
        raw.starts_with(b"  <?xml"),
        "fixture must preserve real leading whitespace before <?xml"
    );

    let dev = load_svd_file(&path).unwrap();
    assert_eq!(dev.name, "GD32F30x_HD");
    assert_eq!(dev.peripherals.len(), 54);

    let gpioa = find_peripheral(&dev, "GPIOA").unwrap();
    let gpiob = find_peripheral(&dev, "GPIOB").unwrap();
    let gpioc = find_peripheral(&dev, "GPIOC").unwrap();
    let gpiod = find_peripheral(&dev, "GPIOD").unwrap();
    assert_eq!(gpioa.base_address, 0x4001_0800);
    assert_eq!(gpiob.base_address, 0x4001_0C00);
    assert_eq!(gpioc.base_address, 0x4001_1000);
    assert_eq!(gpiod.base_address, 0x4001_1400);

    // GPIOD is derived from GPIOC -> GPIOB -> GPIOA; registers must be flattened.
    for gpio in [gpioa, gpiob, gpioc, gpiod] {
        assert!(
            gpio.registers.iter().any(|r| r.name == "CTL0"),
            "{} should inherit CTL0",
            gpio.name
        );
        assert!(gpio.registers.iter().any(|r| r.name == "OCTL"));
    }

    let ctl0 = find_register(gpiod, "CTL0").unwrap();
    assert_eq!(ctl0.address_offset, 0x0);
    assert_eq!(ctl0.size_bits, 32);
    let octl = find_register(gpiod, "OCTL").unwrap();
    assert_eq!(octl.address_offset, 0x0C);

    let md0 = ctl0.fields.iter().find(|f| f.name == "MD0").unwrap();
    assert_eq!((md0.bit_offset, md0.bit_width), (0, 2));
    let ctl0_field = ctl0.fields.iter().find(|f| f.name == "CTL0").unwrap();
    assert_eq!((ctl0_field.bit_offset, ctl0_field.bit_width), (2, 2));
    let ctl7 = ctl0.fields.iter().find(|f| f.name == "CTL7").unwrap();
    assert_eq!((ctl7.bit_offset, ctl7.bit_width), (30, 2));

    // Decoding the reset value 0x44444444: every nibble is 0b0100, so MDx=0 and CTLx=1.
    let decoded = decode_register(ctl0, 0x4444_4444);
    let md0_val = decoded.fields.iter().find(|f| f.name == "MD0").unwrap();
    assert_eq!(md0_val.value, 0);
    let ctl0_val = decoded.fields.iter().find(|f| f.name == "CTL0").unwrap();
    assert_eq!(ctl0_val.value, 1);
    let ctl7_val = decoded.fields.iter().find(|f| f.name == "CTL7").unwrap();
    assert_eq!(ctl7_val.value, 1);

    // Address lookup for BFAR/MMFAR resolution.
    let hit = lookup_address(&dev, 0x4001_140C).unwrap();
    assert_eq!(hit.peripheral, "GPIOD");
    assert_eq!(hit.register.as_deref(), Some("OCTL"));
    assert_eq!(hit.register_address, Some(0x4001_140C));
    assert!(lookup_address(&dev, 0xDEAD_BEEF).is_none());

    // Filtered peripheral listing.
    let gpio = list_peripherals(&dev, Some("gpio"));
    assert_eq!(gpio.len(), 7, "GPIOA..GPIOG expected, got {gpio:?}");
    assert!(gpio.iter().all(|p| p.name.starts_with("GPIO")));
}

#[test]
fn bom_and_leading_whitespace_are_stripped() {
    let xml = "<?xml version=\"1.0\"?><device><name>BOMDEV</name><peripherals>\
        <peripheral><name>P0</name><baseAddress>0x40000000</baseAddress></peripheral>\
        </peripherals></device>";
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(b"  \r\n\t");
    bytes.extend_from_slice(xml.as_bytes());
    let dev = parse_svd_bytes(&bytes).unwrap();
    assert_eq!(dev.name, "BOMDEV");
    assert_eq!(dev.peripherals.len(), 1);
}

#[test]
fn derived_from_chains_register_field_and_namespace_prefixes() {
    let xml = r#"
    <device xmlns:svd="http://www.keil.com/pack/SVD">
      <name>DerivedDev</name>
      <peripherals>
        <peripheral>
          <name>BASE</name>
          <baseAddress>0x40000000</baseAddress>
          <registers>
            <register>
              <name>R1</name>
              <addressOffset>0x0</addressOffset>
              <size>32</size>
              <fields>
                <field>
                  <name>F1</name>
                  <bitRange>[3:0]</bitRange>
                  <enumeratedValues>
                    <enumeratedValue><name>OFF</name><value>0</value></enumeratedValue>
                    <enumeratedValue><name>ON</name><value>0x1</value></enumeratedValue>
                    <enumeratedValue><name>TWO</name><value>2</value></enumeratedValue>
                    <enumeratedValue><name>FOUR</name><value>#0100</value></enumeratedValue>
                  </enumeratedValues>
                </field>
                <field>
                  <name>F2</name>
                  <lsb>8</lsb>
                  <msb>15</msb>
                </field>
              </fields>
            </register>
            <register>
              <name>R2</name>
              <addressOffset>0x4</addressOffset>
              <size>16</size>
              <fields>
                <field>
                  <name>MODE</name>
                  <bitOffset>1</bitOffset>
                  <bitWidth>2</bitWidth>
                  <enumeratedValues>
                    <enumeratedValue><name>A</name><value>0</value></enumeratedValue>
                    <enumeratedValue><name>B</name><value>1</value></enumeratedValue>
                  </enumeratedValues>
                </field>
              </fields>
            </register>
          </registers>
        </peripheral>
        <peripheral svd:derivedFrom="BASE">
          <name>MID</name>
          <baseAddress>0x40001000</baseAddress>
          <registers>
            <register svd:derivedFrom="R1">
              <name>R1_MID</name>
              <addressOffset>0x20</addressOffset>
              <fields>
                <field svd:derivedFrom="F2">
                  <name>F2_COPY</name>
                </field>
              </fields>
            </register>
          </registers>
        </peripheral>
        <peripheral derivedFrom="MID">
          <name>TOP</name>
          <baseAddress>0x40002000</baseAddress>
        </peripheral>
      </peripherals>
    </device>
    "#;
    let dev = parse_svd_str(xml).unwrap();
    let base = find_peripheral(&dev, "BASE").unwrap();
    let r1 = find_register(base, "R1").unwrap();
    let f1 = r1.fields.iter().find(|f| f.name == "F1").unwrap();
    assert_eq!((f1.bit_offset, f1.bit_width), (0, 4));
    let enum_names: Vec<_> = f1
        .enumerated_values
        .iter()
        .map(|e| (e.name.as_str(), e.value))
        .collect();
    assert_eq!(
        enum_names,
        vec![("OFF", 0), ("ON", 1), ("TWO", 2), ("FOUR", 4)]
    );
    let f2 = r1.fields.iter().find(|f| f.name == "F2").unwrap();
    assert_eq!((f2.bit_offset, f2.bit_width), (8, 8));

    let r2 = find_register(base, "R2").unwrap();
    let mode = r2.fields.iter().find(|f| f.name == "MODE").unwrap();
    assert_eq!((mode.bit_offset, mode.bit_width), (1, 2));

    let mid = find_peripheral(&dev, "MID").unwrap();
    assert_eq!(mid.base_address, 0x4000_1000);
    assert!(find_register(mid, "R2").is_some(), "MID inherits R2");
    let r1_mid = find_register(mid, "R1_MID").unwrap();
    assert_eq!(r1_mid.address_offset, 0x20);
    let f2_copy = r1_mid.fields.iter().find(|f| f.name == "F2_COPY").unwrap();
    assert_eq!((f2_copy.bit_offset, f2_copy.bit_width), (8, 8));

    let top = find_peripheral(&dev, "TOP").unwrap();
    assert_eq!(top.base_address, 0x4000_2000);
    assert!(find_register(top, "R1_MID").is_some());
    assert!(find_register(top, "R2").is_some());

    // Enum decoding with all literal formats.
    let decoded = decode_register(r1, 0x0000_0104);
    let f1_dec = decoded.fields.iter().find(|f| f.name == "F1").unwrap();
    assert_eq!(f1_dec.value, 4);
    assert_eq!(f1_dec.enum_name.as_deref(), Some("FOUR"));
    let f2_dec = decoded.fields.iter().find(|f| f.name == "F2").unwrap();
    assert_eq!(f2_dec.value, 1);
}

#[test]
fn corrupt_and_truncated_svd_never_panics() {
    let err = parse_svd_str("<device><name>broken").unwrap_err();
    assert_eq!(err.code, codes::SVD_PARSE_ERROR);
    assert_eq!(err.exit_code().as_i32(), 2);
    let err = parse_svd_bytes(&[]).unwrap_err();
    assert_eq!(err.code, codes::SVD_PARSE_ERROR);

    let real = fs::read(fixture("GD32F30x_HD.svd")).unwrap();
    for len in [1usize, 16, 256, 4096, real.len() / 2, real.len() - 1] {
        // Must never panic; either a parse error or a partial parse is acceptable.
        let _ = parse_svd_bytes(&real[..len]);
    }
    let mut corrupted = real.clone();
    for byte in corrupted.iter_mut().skip(2048).take(64) {
        *byte = 0xFF;
    }
    let _ = parse_svd_bytes(&corrupted);
}

#[test]
fn pdsc_exact_part_maps_to_svd_and_unknown_part_is_svd_not_found() {
    let path = fixture("GigaDevice.GD32F30x_DFP.pdsc");
    let index = PdscIndex::parse_file(&path).unwrap();
    let dev = index.find_device("GD32F303VE").unwrap();
    assert_eq!(dev.name, "GD32F303VE");
    assert_eq!(
        dev.svd_file.as_deref(),
        Some(Path::new("SVD/GD32F30x_HD.svd"))
    );

    // Exact lookup only: unknown density must not silently fall back.
    assert!(index.find_device("GD32F303ZZ").is_none());
    let err = index.resolve_svd_for_part("GD32F303ZZ").unwrap_err();
    assert_eq!(err.code, codes::SVD_NOT_FOUND);
    assert_eq!(err.exit_code().as_i32(), 2);

    // Explicit nonexistent SVD is reported as SVD_NOT_FOUND (exit 2).
    let err = resolve_svd_path(Some(Path::new("Z:/does/not/exist.svd")), None).unwrap_err();
    assert_eq!(err.code, codes::SVD_NOT_FOUND);
    assert_eq!(err.exit_code().as_i32(), 2);
}

#[test]
fn resolve_svd_path_uses_pack_dir_pdsc_exact_part() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp = std::env::temp_dir().join(format!(
        "embedpilot-svd-pack-test-{}-{stamp}",
        std::process::id()
    ));
    fs::create_dir_all(temp.join("SVD")).unwrap();
    fs::copy(
        fixture("GigaDevice.GD32F30x_DFP.pdsc"),
        temp.join("GigaDevice.GD32F30x_DFP.pdsc"),
    )
    .unwrap();
    fs::copy(fixture("GD32F30x_HD.svd"), temp.join("SVD/GD32F30x_HD.svd")).unwrap();

    // Dedicated test binary: no other test concurrently reads these env vars.
    std::env::remove_var("EMBEDPILOT_SVD");
    std::env::set_var("EMBEDPILOT_CMSIS_PACK_DIR", &temp);

    let resolved = resolve_svd_path(None, Some("GD32F303VE")).unwrap();
    assert!(resolved.ends_with(Path::new("SVD").join("GD32F30x_HD.svd")));

    let err = resolve_svd_path(None, Some("GD32F303ZZ")).unwrap_err();
    assert_eq!(err.code, codes::SVD_NOT_FOUND);
    assert_eq!(err.exit_code().as_i32(), 2);

    std::env::remove_var("EMBEDPILOT_CMSIS_PACK_DIR");
    let _ = fs::remove_dir_all(&temp);
}
