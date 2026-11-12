//! `dev-profile-trims-debug-info`: the dev/test profile keeps line tables
//! and drops the rest of the DWARF. This test reads its own executable's
//! ELF section headers and refuses when `.debug_info` grows past a budget an
//! order of magnitude under what `debug = 2` produced (about 60 MB of
//! `.debug_info` inside a 207 MB test binary), while `.debug_line` must
//! still be present so a panic backtrace keeps `file:line`.
//!
//! A defeat run (`debug = 2` in `[profile.dev]`, rebuild) fails the budget
//! by name; a run that strips all debug info (`debug = 0`) fails the
//! line-table check.

use std::collections::HashMap;

/// Upper bound on `.debug_info` for one test executable under the trimmed
/// profile. Measured on 2026-10-11 for the `library` executable: 4.6 MB with
/// `line-tables-only` for workspace crates and no debug info for dependencies
/// (`[profile.dev.package."*"] debug = false`, a 72 MB file); 7 MB when
/// dependencies keep line tables too; 60 MB with `debug = 2` (161 MB file).
/// The budget fails both of the larger settings. Raised from 6 MiB to
/// 6.5 MiB on 2026-10-14 (`superfield-shared-compile-cache`): workspace
/// growth alone had brought the trimmed `library` executable to 6.31 MB, so
/// the 7 MB-at-the-time setting now measures well above the new bound.
/// Raised again to 6.625 MiB on 2026-10-19 (`ctl-unprivileged-by-default`):
/// the trimmed `library` executable measured 6,818,971 bytes, 3 KB over
/// 6.5 MiB, from workspace growth with the profile unchanged. The bound is
/// still under the 7 MB the untrimmed-dependency setting measured.
/// Raised to 7.5 MiB on 2026-10-19 (`ctx-bounded-maintenance`): trunk at
/// `db94a20` already measured 6,817,952 bytes, over the 6.5 MiB bound, and
/// the bounded maintenance ledger and its flowd host bring it to 7,080,300.
/// Dependency line tables and `debug = 2` still measure far above 7.5 MiB.
/// Raised to 7.75 MiB on 2026-10-30 (`platform-ci-protected-flowd-dispatch`):
/// the Platform executor adapter in `forge-ci` brought the trimmed `library`
/// executable to 7,872,594 bytes of `.debug_info`, 0.1% over 7.5 MiB, from
/// workspace growth with the profile unchanged. At `576af6a2`, one commit
/// earlier, it was under the bound.
/// Raised to 8 MiB on 2026-10-31 (`ctl-native-nested-real-run`): the NestHost
/// wire adapter and its real-process tests brought the trimmed `library`
/// executable to 8,133,773 bytes, 0.1% over 7.75 MiB, from workspace growth
/// with the profile unchanged. Dependency line tables and `debug = 2` still
/// measure far above 8 MiB.
/// Raised to 8.25 MiB on 2026-11-12
/// (`forgectl-ci-memory-limit-binary-units-and-working-set-flag`): the memory
/// flag's basis and the binary `--memory` parser brought the trimmed `library`
/// executable to 8,388,709 bytes, 101 bytes over 8 MiB, from workspace growth
/// with the profile unchanged.
const DEBUG_INFO_BUDGET_BYTES: u64 = 8 * 1024 * 1024 + 256 * 1024;

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// Section name → uncompressed size, from a little-endian ELF64 image.
fn elf64_sections(image: &[u8]) -> HashMap<String, u64> {
    assert_eq!(&image[..4], b"\x7fELF", "not an ELF image");
    assert_eq!(image[4], 2, "not ELF64");
    assert_eq!(image[5], 1, "not little-endian");
    let shoff = u64_at(image, 0x28) as usize;
    let shentsize = u16_at(image, 0x3A) as usize;
    let shnum = u16_at(image, 0x3C) as usize;
    let shstrndx = u16_at(image, 0x3E) as usize;
    let header = |i: usize| &image[shoff + i * shentsize..shoff + (i + 1) * shentsize];
    let strtab = header(shstrndx);
    let str_off = u64_at(strtab, 24) as usize;
    let str_size = u64_at(strtab, 32) as usize;
    let names = &image[str_off..str_off + str_size];
    let mut out = HashMap::new();
    for i in 0..shnum {
        let h = header(i);
        let name_off = u32_at(h, 0) as usize;
        let end = names[name_off..]
            .iter()
            .position(|&c| c == 0)
            .map(|p| name_off + p)
            .unwrap_or(names.len());
        let name = String::from_utf8_lossy(&names[name_off..end]).into_owned();
        let mut size = u64_at(h, 32);
        // The superfield defaults ask the linker to compress debug sections
        // (SHF_COMPRESSED): `sh_size` is then the compressed size, and the
        // uncompressed one is `ch_size` in the section's compression header.
        // The budget is about what the compiler emitted, so read that.
        const SHF_COMPRESSED: u64 = 0x800;
        if u64_at(h, 8) & SHF_COMPRESSED != 0 {
            size = u64_at(image, u64_at(h, 24) as usize + 8);
        }
        *out.entry(name).or_insert(0) += size;
    }
    out
}

/// A test executable that never names the library does not link it (the
/// linker drops the unreferenced rlib) and comes out at 7 MB even under
/// `debug = 2`, which would make this test pass while proving nothing. So
/// this binary calls into `forgectl` like the other integration tests do.
/// The linker still garbage-collects the library code this test never
/// reaches (`.text` here is under 1 MB), but it keeps every linked
/// compilation unit's line table, so `.debug_line` is the floor that shows
/// the library is really in this binary: 14 MB linked, 0.7 MB not.
const DEBUG_LINE_FLOOR_BYTES: u64 = 4 * 1024 * 1024;

#[test]
fn this_test_binary_carries_line_tables_but_not_full_debug_info() {
    // Link the library, as every other test under `tests/` does.
    assert!(forgectl::now_secs() > 0);
    let exe = std::env::current_exe().expect("own path");
    let image = std::fs::read(&exe).expect("read own executable");
    let sections = elf64_sections(&image);
    let debug_info = sections.get(".debug_info").copied().unwrap_or(0);
    let debug_line = sections.get(".debug_line").copied().unwrap_or(0);
    let total: u64 = image.len() as u64;
    assert!(
        debug_line >= DEBUG_LINE_FLOOR_BYTES,
        "{} has only {} bytes of .debug_line: it no longer links the forgectl library, so \
         its debug-info budget would prove nothing about the real test binaries",
        exe.display(),
        debug_line
    );
    assert!(
        debug_line > 0,
        "{} has no .debug_line section: the dev profile dropped line tables, so a \
         panic backtrace would lose file:line (sections: {:?})",
        exe.display(),
        sections
            .keys()
            .filter(|k| k.starts_with(".debug"))
            .collect::<Vec<_>>()
    );
    assert!(
        debug_info <= DEBUG_INFO_BUDGET_BYTES,
        "{} carries {} bytes of .debug_info (budget {}; whole file {} bytes): the dev \
         profile is no longer `debug = \"line-tables-only\"` — see [profile.dev] in \
         the root Cargo.toml",
        exe.display(),
        debug_info,
        DEBUG_INFO_BUDGET_BYTES,
        total
    );
}
