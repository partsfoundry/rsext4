//! Print the manifest of an ext4 image as rsext4 reads it: the side under test of the comparison
//! with debugfs in `debugfs-compare/`.
//!
//! Usage: `cargo run --example read_manifest -- <image> <sector-size>`
//!
//! The image is opened read-only as a device of `<sector-size>`-byte logical sectors (512 or 4096)
//! and mounted read-only with journal replay off. The output is one line per directory entry, in
//! the fields `debugfs-compare/debugfs_manifest.py` prints, sorted by path, so the two manifests
//! compare line for line; `debugfs-compare/compare.py` does that over the generated corpus. A mount
//! the crate refuses prints one `MOUNT-ERROR` line with the error and exits 2. An error on one
//! entry is printed in that entry's line rather than ending the walk.
//!
//! The Castagnoli cyclic redundancy check (CRC32C) runs on the CPU's instructions where this
//! process can promise them, and on the table-driven code elsewhere (`select_checksum_path`).
//! Setting `RSEXT4_REQUIRE_CRC32C_PATH` to `instructions` or `table` makes a run that would take
//! the other path exit 70 before it reads anything, so a CI leg cannot judge the wrong path
//! unnoticed.

use std::{fs::File, io::Write, os::unix::fs::FileExt};

use rsext4::{error::Ext4Result, *};

/// The environment variable that requires one checksum path.
const REQUIRED_PATH_VARIABLE: &str = "RSEXT4_REQUIRE_CRC32C_PATH";

/// How many bytes of a file one read asks for.
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// The most extents one file's map may hold before the reader marks it incomplete.
const MAXIMUM_EXTENTS: usize = 100_000;

struct Image {
    file: File,
    sector_bytes: u32,
    sectors: u64,
}

impl BlockIo for Image {
    fn read(&mut self, buffer: &mut [u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        let length = self.sector_bytes as usize * count as usize;
        if buffer.len() < length {
            return Err(Ext4Error::buffer_too_small(buffer.len(), length));
        }
        self.file
            .read_exact_at(
                &mut buffer[..length],
                sector.raw() * u64::from(self.sector_bytes),
            )
            .map_err(|_| Ext4Error::io())
    }
    fn write(&mut self, _: &[u8], _: SectorId, _: u32) -> Ext4Result<()> {
        Err(Ext4Error::read_only())
    }
    fn flush(&mut self) -> Ext4Result<()> {
        Ok(())
    }
    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(self.sector_bytes, self.sectors)
    }
    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            read_only: true,
            ..DeviceCapabilities::default()
        }
    }
}

/// A read-only mount writes no time, so one fixed time serves.
struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        Ok(Ext4Timestamp::new(1_600_000_000, 0))
    }
}

type FileSystem = Ext4<Image, MountedServices<(), NoopObserver, ()>>;

fn main() {
    select_checksum_path();
    let mut file_system = mount_from_arguments();
    let mut lines = walk(&mut file_system);
    lines.sort();
    let mut out = std::io::stdout().lock();
    for line in lines {
        writeln!(out, "{line}").expect("standard output takes the manifest");
    }
}

/// Turn on the CRC32C instructions where this process can promise them, and exit 70 when
/// `RSEXT4_REQUIRE_CRC32C_PATH` names a path other than the one taken.
fn select_checksum_path() {
    let path = if enable_instructions() {
        assert!(rsext4::crc32c::hardware_crc32c_enabled());
        "instructions"
    } else {
        "table"
    };
    if let Some(required) = std::env::var_os(REQUIRED_PATH_VARIABLE)
        && required != path
    {
        eprintln!(
            "{REQUIRED_PATH_VARIABLE}={} but this binary computes CRC32C with the {path} path",
            required.to_string_lossy()
        );
        std::process::exit(70);
    }
}

/// aarch64: std reads `HWCAP_CRC32` on Linux, which Linux sets only when every CPU has the CRC32
/// (cyclic redundancy check) extension and refuses to bring up a later CPU that lacks it; on macOS
/// it reads a sysctl that describes the whole machine. Either way the answer covers every CPU this
/// process may run on.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
fn enable_instructions() -> bool {
    if !std::arch::is_aarch64_feature_detected!("crc") {
        return false;
    }
    // SAFETY: the detection above describes every CPU this process may run on (see the function's
    // comment), and each implements the CRC32 extension.
    unsafe { rsext4::crc32c::enable_hardware_crc32c() };
    true
}

/// x86_64: only a build with `-C target-feature=+sse4.2`, which already assumes the `sse4.2`
/// instructions wherever it runs. A run-time CPUID (CPU identification) read describes only the CPU
/// that made it, so it is not used.
#[cfg(all(target_arch = "x86_64", target_feature = "sse4.2"))]
fn enable_instructions() -> bool {
    // SAFETY: this binary is built with SSE4.2 enabled, so the compiler may already have emitted
    // SSE4.2 instructions anywhere in it; it runs correctly only where every CPU has them, which
    // is the promise rsext4 asks for.
    unsafe { rsext4::crc32c::enable_hardware_crc32c() };
    true
}

/// Any other architecture, riscv64 among them: rsext4 has no instruction path there.
#[cfg(not(any(
    all(target_arch = "aarch64", target_endian = "little"),
    all(target_arch = "x86_64", target_feature = "sse4.2")
)))]
fn enable_instructions() -> bool {
    false
}

/// Open the image the arguments name and mount it read-only, or exit: 64 on a usage error, 2 with
/// one `MOUNT-ERROR` line when the crate refuses the mount.
fn mount_from_arguments() -> FileSystem {
    let arguments: Vec<String> = std::env::args().collect();
    if arguments.len() != 3 {
        eprintln!("usage: read_manifest <image> <sector-size>");
        std::process::exit(64);
    }
    let sector_bytes: u32 = arguments[2]
        .parse()
        .expect("the sector size is a number of bytes");
    let file = File::open(&arguments[1]).expect("the image opens for reading");
    let sectors = file.metadata().expect("the image has a length").len() / u64::from(sector_bytes);
    let image = Image {
        file,
        sector_bytes,
        sectors,
    };
    let services = MountServices::new(FixedClock, (), NoopObserver);
    match Ext4::mount(image, services, MountOptions::read_only_no_journal_replay()) {
        Ok(file_system) => file_system,
        Err(error) => {
            println!("MOUNT-ERROR\t{error:?}");
            std::process::exit(2);
        }
    }
}

/// One manifest line per entry under the root, unsorted, walking every directory.
fn walk(file_system: &mut FileSystem) -> Vec<String> {
    let mut lines = Vec::new();
    let mut stack = vec![(Vec::new(), file_system.root_inode())];
    while let Some((prefix, directory)) = stack.pop() {
        let mut cursor = DirectoryCursor::Start;
        loop {
            let entries = match file_system.read_directory(directory, cursor, 256) {
                Ok(entries) => entries,
                Err(error) => {
                    lines.push(format!(
                        "{}\tREADDIR-ERROR\t{error:?}",
                        String::from_utf8_lossy(&prefix)
                    ));
                    break;
                }
            };
            let Some(last) = entries.last() else { break };
            cursor = last.next_cursor;
            for entry in &entries {
                if entry.name == b"." || entry.name == b".." {
                    continue;
                }
                let mut path = prefix.clone();
                path.push(b'/');
                path.extend_from_slice(&entry.name);
                let status = match file_system.inode(entry.inode) {
                    Ok(status) => status,
                    Err(error) => {
                        lines.push(format!("{}\tINODE-ERROR\t{error:?}", text_or_hex(&path)));
                        continue;
                    }
                };
                if matches!(status.file_type(), DirectoryEntryType::Directory) {
                    stack.push((path.clone(), entry.inode));
                }
                lines.push(entry_line(file_system, &path, entry.inode, &status));
            }
            if cursor == DirectoryCursor::End {
                break;
            }
        }
    }
    lines
}

/// The manifest line of one entry, in `debugfs-compare/debugfs_manifest.py`'s fields.
fn entry_line(
    file_system: &mut FileSystem,
    path: &[u8],
    number: InodeNumber,
    status: &InodeInfo,
) -> String {
    let kind = format!("{:?}", status.file_type());
    let content = content_of(file_system, number, status);
    let extents = if matches!(
        status.file_type(),
        DirectoryEntryType::RegularFile | DirectoryEntryType::Directory
    ) {
        extents_of(file_system, number)
    } else {
        String::from("-")
    };
    let attributes = attributes_of(file_system, number);
    format!(
        "{}\t{}\t{kind}\t{:o}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{content}\t{attributes}\t{extents}",
        text_or_hex(path),
        number.raw(),
        status.mode & 0o7777,
        status.uid,
        status.gid,
        status.links,
        status.size,
        time_of(status.atime),
        time_of(status.ctime),
        time_of(status.mtime),
        status.btime.map_or(String::from("-"), time_of),
    )
}

/// A time as `debugfs-compare/debugfs_manifest.py` prints it: signed seconds since 1970, with a
/// nine-digit nanosecond part when it is not zero.
fn time_of(time: Ext4Timestamp) -> String {
    if time.nsec == 0 {
        time.sec.to_string()
    } else {
        format!("{}.{:09}", time.sec, time.nsec)
    }
}

/// A file's length and 64-bit Fowler-Noll-Vo hash, a symbolic link's target in hexadecimal, or
/// `-` for anything else.
fn content_of(file_system: &mut FileSystem, number: InodeNumber, status: &InodeInfo) -> String {
    let is_link = matches!(status.file_type(), DirectoryEntryType::Symlink);
    if !is_link && !matches!(status.file_type(), DirectoryEntryType::RegularFile) {
        return String::from("-");
    }
    let mut bytes = Vec::new();
    let mut chunk = vec![0u8; READ_CHUNK_BYTES];
    loop {
        match file_system.read_inode(number, bytes.len() as u64, &mut chunk) {
            Ok(0) => break,
            Ok(read) => bytes.extend_from_slice(&chunk[..read]),
            Err(error) => return format!("READ-ERROR {error:?}"),
        }
    }
    if is_link {
        hex(&bytes)
    } else {
        format!("{}:{:016x}", bytes.len(), fowler_noll_vo(&bytes))
    }
}

/// The leaf extents as `logical+length@physical`, in blocks, with `u` marking an unwritten one.
fn extents_of(file_system: &mut FileSystem, number: InodeNumber) -> String {
    let map = match file_system.inode_extents(
        number,
        0,
        u64::MAX / 2,
        FileExtentTarget::Data,
        MAXIMUM_EXTENTS,
    ) {
        Ok(map) => map,
        Err(error) => return format!("EXTENT-ERROR {error:?}"),
    };
    let block = file_system.statfs().block_size;
    let mut parts: Vec<String> = map
        .extents
        .iter()
        .map(|extent| match extent.state {
            FileExtentState::Inline => String::from("inline"),
            state => format!(
                "{}+{}@{}{}",
                extent.logical_start / block,
                extent.length.div_ceil(block),
                extent.physical_start / block,
                if state == FileExtentState::Unwritten {
                    "u"
                } else {
                    ""
                }
            ),
        })
        .collect();
    if !map.complete {
        parts.push(String::from("INCOMPLETE"));
    }
    if parts.is_empty() {
        String::from("none")
    } else {
        parts.join(",")
    }
}

/// Every extended attribute as `name=length:hash`, sorted, or `none`.
fn attributes_of(file_system: &mut FileSystem, number: InodeNumber) -> String {
    let names = match file_system.list_xattrs(number) {
        Ok(names) => names,
        Err(error) => return format!("XATTR-ERROR {error:?}"),
    };
    let mut attributes: Vec<String> = names
        .iter()
        .map(|name| {
            let full = format!(
                "{}{}",
                namespace_prefix(name.namespace),
                String::from_utf8_lossy(&name.name)
            );
            match file_system.get_xattr(number, name.namespace, &name.name) {
                Ok(value) => format!("{full}={}:{:016x}", value.len(), fowler_noll_vo(&value)),
                Err(error) => format!("{full}=ERROR {error:?}"),
            }
        })
        .collect();
    attributes.sort();
    if attributes.is_empty() {
        String::from("none")
    } else {
        attributes.join(",")
    }
}

/// The prefix an attribute's name carries in its namespace, or the whole name for the two Portable
/// Operating System Interface (POSIX) access control lists, which have no name of their own.
fn namespace_prefix(namespace: XattrNamespace) -> String {
    match namespace {
        XattrNamespace::User => "user.".into(),
        XattrNamespace::Trusted => "trusted.".into(),
        XattrNamespace::Security => "security.".into(),
        XattrNamespace::System => "system.".into(),
        XattrNamespace::PosixAclAccess => "system.posix_acl_access".into(),
        XattrNamespace::PosixAclDefault => "system.posix_acl_default".into(),
        other => format!("{other:?}."),
    }
}

/// The 64-bit Fowler-Noll-Vo hash, variant 1a, which `debugfs-compare/debugfs_manifest.py` prints
/// too.
fn fowler_noll_vo(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Lowercase hexadecimal, two digits a byte.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A path as text when it is UTF-8, else in hexadecimal.
fn text_or_hex(path: &[u8]) -> String {
    String::from_utf8(path.to_vec()).unwrap_or_else(|_| hex(path))
}
