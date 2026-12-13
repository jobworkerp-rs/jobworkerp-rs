//! Static inspection of a plugin library before it is loaded.
//!
//! `dlopen` runs a library's constructors, so a library is checked here by
//! reading its headers and dynamic symbol table only, before it is loaded.
//! Only V2 plugins are accepted: the loader falls back to the V1 and legacy
//! entry points when the V2 vtable check fails, and those pass Rust trait
//! objects across FFI, which is undefined behavior unless the plugin was
//! built with the same compiler and dependency versions as the host.
//!
//! This keeps libraries built for another host or against the pre-V2 ABI
//! from being loaded by mistake. It is not a defense against a crafted
//! file: `dlsym` resolves symbols through the dynamic segment, which such a
//! file can make disagree with the section headers read here. Whether a
//! library may run at all is decided by where it comes from.
//!
//! Known limits: a position-independent executable is also `ET_DYN` and
//! passes the shared-library check (glibc refuses to `dlopen` it anyway),
//! and an ELF file without section headers is rejected because `object`
//! finds its dynamic symbols through the section headers.

use super::loader::{
    LOAD_LEGACY_PLUGIN_SYMBOL, LOAD_MULTI_METHOD_PLUGIN_SYMBOL, LOAD_PLUGIN_V2_SYMBOL,
};
use object::read::{NameOrOrdinal, ReadCache};
use object::{Architecture, BinaryFormat, FileKind, Object, ObjectKind};
use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;

/// Why a file is not accepted as a V2 plugin library.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PluginFileRejection {
    #[error("cannot read the plugin file: {0}")]
    Unreadable(String),
    #[error("not a shared library format of this host ({expected})")]
    UnsupportedFormat { expected: &'static str },
    #[error("malformed plugin file: {0}")]
    Malformed(String),
    #[error("not a shared library")]
    NotSharedLibrary,
    #[error("built for {found}, but this host is {expected}")]
    ArchMismatch {
        found: String,
        expected: &'static str,
    },
    #[error("missing the V2 plugin entry point `{LOAD_PLUGIN_V2_SYMBOL}`")]
    MissingV2Entry,
    #[error("exports pre-V2 plugin entry points: {}", .0.join(", "))]
    HasV1OrLegacyEntry(Vec<&'static str>),
}

/// Checks the plugin library at `path` without loading it.
pub fn check_v2_plugin_file(path: &Path) -> Result<(), PluginFileRejection> {
    let file = File::open(path).map_err(|e| PluginFileRejection::Unreadable(e.to_string()))?;
    check_v2_plugin(file)
}

/// Checks a plugin library read from `reader` without loading it.
///
/// Blocking: reads the file. Only the parts the check needs are read, so a
/// large library is not held in memory as a whole.
pub fn check_v2_plugin<R: Read + Seek>(reader: R) -> Result<(), PluginFileRejection> {
    let (format_name, host_kinds) = HOST_LIBRARY_FORMAT;
    let unsupported = || PluginFileRejection::UnsupportedFormat {
        expected: format_name,
    };
    let cache = ReadCache::new(reader);
    let kind = FileKind::parse(&cache).map_err(|_| unsupported())?;
    if !host_kinds.contains(&kind) {
        return Err(unsupported());
    }
    // The format is known from here on, so a parse failure means a broken
    // file, which is rejected rather than handed to dlopen.
    let file = object::File::parse(&cache).map_err(malformed)?;
    if file.kind() != ObjectKind::Dynamic {
        return Err(PluginFileRejection::NotSharedLibrary);
    }
    let host_little_endian = cfg!(target_endian = "little");
    if host_architecture() != Some(file.architecture())
        || file.is_little_endian() != host_little_endian
    {
        return Err(PluginFileRejection::ArchMismatch {
            found: describe_architecture(file.architecture(), file.is_little_endian()),
            expected: std::env::consts::ARCH,
        });
    }
    let format = file.format();
    let mut entry_points = EntryPoints::default();
    for export in file.exports().map_err(malformed)? {
        if let NameOrOrdinal::Name(name) = export.map_err(malformed)?.name() {
            entry_points.note(exported_name(format, name));
        }
    }
    entry_points.verdict()
}

/// The library format this host's loader opens: its name and the file
/// kinds that have it. Universal (fat) Mach-O binaries are left out: the
/// loader would pick a slice that this check did not look at.
const HOST_LIBRARY_FORMAT: (&str, &[FileKind]) = if cfg!(target_os = "macos") {
    ("Mach-O", &[FileKind::MachO32, FileKind::MachO64])
} else if cfg!(target_os = "linux") {
    ("ELF", &[FileKind::Elf32, FileKind::Elf64])
} else {
    ("none supported", &[])
};

/// Which loader entry points a library exports.
#[derive(Default)]
struct EntryPoints {
    v2: bool,
    multi_method: bool,
    legacy: bool,
}

impl EntryPoints {
    /// `name` as the loader looks it up (see [`exported_name`]).
    fn note(&mut self, name: &[u8]) {
        if name == LOAD_PLUGIN_V2_SYMBOL.as_bytes() {
            self.v2 = true;
        } else if name == LOAD_MULTI_METHOD_PLUGIN_SYMBOL.as_bytes() {
            self.multi_method = true;
        } else if name == LOAD_LEGACY_PLUGIN_SYMBOL.as_bytes() {
            self.legacy = true;
        }
    }

    /// Accepts the V2 entry point alone. Pre-V2 entry points are reported
    /// before a missing V2 one, so each library gets one definite reason.
    fn verdict(self) -> Result<(), PluginFileRejection> {
        let pre_v2: Vec<&'static str> = [
            (self.multi_method, LOAD_MULTI_METHOD_PLUGIN_SYMBOL),
            (self.legacy, LOAD_LEGACY_PLUGIN_SYMBOL),
        ]
        .into_iter()
        .filter_map(|(exported, symbol)| exported.then_some(symbol))
        .collect();
        if !pre_v2.is_empty() {
            return Err(PluginFileRejection::HasV1OrLegacyEntry(pre_v2));
        }
        if !self.v2 {
            return Err(PluginFileRejection::MissingV2Entry);
        }
        Ok(())
    }
}

/// The name `dlsym` resolves for an exported symbol: Mach-O prefixes C
/// symbol names with `_`.
fn exported_name(format: BinaryFormat, name: &[u8]) -> &[u8] {
    match format {
        BinaryFormat::MachO => name.strip_prefix(b"_").unwrap_or(name),
        _ => name,
    }
}

fn malformed(e: object::read::Error) -> PluginFileRejection {
    PluginFileRejection::Malformed(e.to_string())
}

fn host_architecture() -> Option<Architecture> {
    Some(match std::env::consts::ARCH {
        "x86_64" => Architecture::X86_64,
        "aarch64" => Architecture::Aarch64,
        "x86" => Architecture::I386,
        "arm" => Architecture::Arm,
        "riscv64" => Architecture::Riscv64,
        "powerpc64" => Architecture::PowerPc64,
        "s390x" => Architecture::S390x,
        "loongarch64" => Architecture::LoongArch64,
        _ => return None,
    })
}

fn describe_architecture(architecture: Architecture, little_endian: bool) -> String {
    let byte_order = if little_endian {
        "little-endian"
    } else {
        "big-endian"
    };
    format!("{architecture:?} ({byte_order})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::test_common::built_plugin;

    fn check_v2_symbols(
        names: impl IntoIterator<Item = &'static str>,
    ) -> Result<(), PluginFileRejection> {
        let mut entry_points = EntryPoints::default();
        for name in names {
            entry_points.note(name.as_bytes());
        }
        entry_points.verdict()
    }

    fn v1_and_legacy() -> Vec<&'static str> {
        vec![LOAD_MULTI_METHOD_PLUGIN_SYMBOL, LOAD_LEGACY_PLUGIN_SYMBOL]
    }

    #[test]
    fn a_v2_entry_point_alone_is_accepted() {
        assert_eq!(check_v2_symbols([LOAD_PLUGIN_V2_SYMBOL]), Ok(()));
        assert_eq!(
            check_v2_symbols([
                "rust_eh_personality",
                LOAD_PLUGIN_V2_SYMBOL,
                "free_multi_method_plugin_v2"
            ]),
            Ok(())
        );
    }

    #[test]
    fn a_pre_v2_entry_point_beside_v2_is_rejected() {
        assert_eq!(
            check_v2_symbols([LOAD_PLUGIN_V2_SYMBOL, LOAD_MULTI_METHOD_PLUGIN_SYMBOL]),
            Err(PluginFileRejection::HasV1OrLegacyEntry(vec![
                LOAD_MULTI_METHOD_PLUGIN_SYMBOL
            ]))
        );
        assert_eq!(
            check_v2_symbols([LOAD_LEGACY_PLUGIN_SYMBOL, LOAD_PLUGIN_V2_SYMBOL]),
            Err(PluginFileRejection::HasV1OrLegacyEntry(vec![
                LOAD_LEGACY_PLUGIN_SYMBOL
            ]))
        );
        assert_eq!(
            check_v2_symbols(v1_and_legacy()),
            Err(PluginFileRejection::HasV1OrLegacyEntry(v1_and_legacy()))
        );
    }

    #[test]
    fn a_library_without_the_v2_entry_point_is_rejected() {
        assert_eq!(
            check_v2_symbols(["free_multi_method_plugin_v2"]),
            Err(PluginFileRejection::MissingV2Entry)
        );
        assert_eq!(
            check_v2_symbols(Vec::<&str>::new()),
            Err(PluginFileRejection::MissingV2Entry)
        );
    }

    #[test]
    fn mach_o_names_lose_their_leading_underscore_and_elf_names_do_not() {
        assert_eq!(
            exported_name(BinaryFormat::MachO, b"_load_multi_method_plugin_v2"),
            LOAD_PLUGIN_V2_SYMBOL.as_bytes()
        );
        assert_eq!(
            exported_name(BinaryFormat::Elf, b"_load_multi_method_plugin_v2"),
            b"_load_multi_method_plugin_v2"
        );
        assert_eq!(
            exported_name(BinaryFormat::Elf, LOAD_PLUGIN_V2_SYMBOL.as_bytes()),
            LOAD_PLUGIN_V2_SYMBOL.as_bytes()
        );
    }

    #[test]
    fn built_v2_plugins_are_accepted() {
        for package in ["plugin_runner_cancel_test", "plugin_runner_panic_ctor_test"] {
            assert_eq!(
                check_v2_plugin_file(&built_plugin(package)),
                Ok(()),
                "{package}"
            );
        }
    }

    #[test]
    fn built_v1_and_legacy_plugins_are_rejected() {
        assert_eq!(
            check_v2_plugin_file(&built_plugin("plugin_runner_hello")),
            Err(PluginFileRejection::HasV1OrLegacyEntry(vec![
                LOAD_MULTI_METHOD_PLUGIN_SYMBOL
            ]))
        );
        assert_eq!(
            check_v2_plugin_file(&built_plugin("legacy_compat_test")),
            Err(PluginFileRejection::HasV1OrLegacyEntry(vec![
                LOAD_LEGACY_PLUGIN_SYMBOL
            ]))
        );
    }

    #[test]
    fn an_open_file_is_checked_like_a_path() {
        let file = File::open(built_plugin("plugin_runner_cancel_test")).unwrap();
        assert_eq!(check_v2_plugin(file), Ok(()));
    }

    #[test]
    fn a_missing_file_is_unreadable() {
        assert!(matches!(
            check_v2_plugin_file(Path::new("/nonexistent/libplugin.so")),
            Err(PluginFileRejection::Unreadable(_))
        ));
    }

    #[test]
    fn a_text_file_is_not_a_library() {
        assert!(matches!(
            check_v2_plugin(std::io::Cursor::new(b"not a library".to_vec())),
            Err(PluginFileRejection::UnsupportedFormat { .. })
        ));
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    mod hand_made_elf {
        use super::*;
        use object::elf::{EM_AARCH64, EM_X86_64, ET_DYN, ET_EXEC, FileType, Machine};
        use std::io::Cursor;

        const HOST_MACHINE: Machine = if cfg!(target_arch = "x86_64") {
            EM_X86_64
        } else {
            EM_AARCH64
        };
        const OTHER_MACHINE: Machine = if cfg!(target_arch = "x86_64") {
            EM_AARCH64
        } else {
            EM_X86_64
        };

        /// An ELF64 header with no program or section headers.
        fn elf_header(
            FileType(e_type): FileType,
            Machine(machine): Machine,
            little_endian: bool,
        ) -> Vec<u8> {
            let u16_bytes = |v: u16| {
                if little_endian {
                    v.to_le_bytes()
                } else {
                    v.to_be_bytes()
                }
            };
            let mut header = vec![0u8; 64];
            header[..4].copy_from_slice(b"\x7fELF");
            header[4] = 2; // ELFCLASS64
            header[5] = if little_endian { 1 } else { 2 };
            header[6] = 1; // EV_CURRENT
            header[16..18].copy_from_slice(&u16_bytes(e_type));
            header[18..20].copy_from_slice(&u16_bytes(machine));
            let version = if little_endian {
                1u32.to_le_bytes()
            } else {
                1u32.to_be_bytes()
            };
            header[20..24].copy_from_slice(&version);
            header[52..54].copy_from_slice(&u16_bytes(64)); // e_ehsize
            header
        }

        #[test]
        fn a_library_for_another_architecture_is_rejected() {
            assert!(matches!(
                check_v2_plugin(Cursor::new(elf_header(ET_DYN, OTHER_MACHINE, true))),
                Err(PluginFileRejection::ArchMismatch { .. })
            ));
        }

        #[test]
        fn a_library_of_the_other_byte_order_is_rejected() {
            assert!(matches!(
                check_v2_plugin(Cursor::new(elf_header(ET_DYN, HOST_MACHINE, false))),
                Err(PluginFileRejection::ArchMismatch { .. })
            ));
        }

        #[test]
        fn an_executable_is_not_a_shared_library() {
            assert_eq!(
                check_v2_plugin(Cursor::new(elf_header(ET_EXEC, HOST_MACHINE, true))),
                Err(PluginFileRejection::NotSharedLibrary)
            );
        }

        #[test]
        fn a_truncated_elf_is_malformed() {
            let mut header = elf_header(ET_DYN, HOST_MACHINE, true);
            // Section headers that the file is too short to hold.
            header[40..48].copy_from_slice(&64u64.to_le_bytes()); // e_shoff
            header[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
            header[60..62].copy_from_slice(&4u16.to_le_bytes()); // e_shnum
            assert!(matches!(
                check_v2_plugin(Cursor::new(header)),
                Err(PluginFileRejection::Malformed(_))
            ));
        }

        #[test]
        fn a_host_library_header_without_symbols_lacks_the_v2_entry_point() {
            assert_eq!(
                check_v2_plugin(Cursor::new(elf_header(ET_DYN, HOST_MACHINE, true))),
                Err(PluginFileRejection::MissingV2Entry)
            );
        }
    }
}
