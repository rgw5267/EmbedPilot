# M2 ELF/DWARF fixture firmware

Minimal Cortex-M4 firmware used by `ep-target` / `ep-daemon` / `ep-cli` tests.
It contains multiple functions on distinct source lines (`main`,
`unwind_mid`, `helper_compute`, `trigger_hardfault`), globals (`g_boot_config`
struct with `timeout_ms`, `retry_count`, `enable`, `mode`, `flags`, `g_counter`,
`g_array[4]`, `g_counter_ptr`, `g_mode` enum) and a valid Cortex-M4 vector table
at `0x08000000` with SRAM at `0x20000000`.

## Toolchain versions

- Keil MDK Professional 5.35 (`C:\Keil_v5\ARM\ARMCLANG\bin`)
- ARM Compiler 6.16 (`armclang.exe`, build `armclang [5dfeb700]`)
- Linker: `armlink.exe` component of ARM Compiler 6.16 (`armlink [5dfeaa00]`, embedded in ELF comment)
- Image converter: `fromelf.exe` (ARM Compiler 6.16)
- Flags: `-target arm-arm-none-eabi -mcpu=cortex-m4 -mthumb -mfpu=fpv4-sp-d16 -mfloat-abi=hard -g -O0`
- Note: `armlink` does not accept `--version` (returns L3900U); its component
  build tag `[5dfeaa00]` is verified via `fromelf` ELF header output.

## Reproduce build

Run from the repository root (PowerShell):

```powershell
pwsh scripts/m2-fixture/build.ps1
# Or with a custom ARMCLANG directory:
pwsh scripts/m2-fixture/build.ps1 -KeilRoot "C:\Keil_v5\ARM\ARMCLANG\bin"
```

Intermediate object files are written to `scripts/m2-fixture/build/` (ignored by
`.gitignore`). Final outputs are committed in `crates/ep-target/tests/fixtures/`:

- `m2_dwarf_fixture.axf` (~13 KB ELF with `.debug_info`, `.debug_line`, `.debug_abbrev`, `.debug_frame`, `.symtab`)
- `m2_dwarf_fixture.bin` (~920 bytes raw flash image starting at `0x08000000`)

The tests never hard-code compiler-specific function addresses: they look up
symbols (`main`, `helper_compute`, `unwind_mid`, `trigger_hardfault`) from the
ELF symbol table first, then query address -> source line / CFI unwind.
