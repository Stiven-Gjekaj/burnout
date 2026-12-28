//! A drive of Windows To Go: one edition of the install image of a Windows
//! ISO, applied to an NTFS partition, with the boot files and a BCD store on
//! a FAT32 system partition. The drive starts Windows itself, through UEFI
//! or through a BIOS.
//!
//! Both layouts have two partitions. The system partition goes from 1 MiB
//! for 300 MiB, in FAT32. The Windows partition goes from 512 MiB to 1 MiB
//! before the end of the drive, in NTFS.
//!
//! - For UEFI, the table is a GPT, and the system partition is the EFI
//!   system partition. The last MiB holds the copy of the GPT. A drive with
//!   this layout, written to a disk image, started Windows 11 25H2 Pro of
//!   the Arm64 ISO to its first-run setup in QEMU on 2026-11-11, with no
//!   program of Windows in the path.
//! - For a BIOS, the table is an MBR with the boot code of Burnout, and the
//!   system partition is active. Its boot code loads `bootmgr`, which reads
//!   `\Boot\BCD`. Windows starts from a BIOS only on an MBR disk. The
//!   partition also holds the files and the store of the drive for UEFI,
//!   with the partitions of the MBR. So UEFI starts the same drive. A
//!   drive with this layout started Windows 11 25H2 Pro of the x64 ISO to
//!   its first-run setup in QEMU with OVMF on 2026-11-12.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};

use burnout_core::{
    BlockTarget, Error, MemorySource, Progress, ProgressEvent, Result, SectorIo, Stage, Window,
};
use burnout_layout::bcd::{store_bytes, BcdDrive, Device};
use burnout_layout::gpt::{gpt, GptPartition, BASIC_DATA, EFI_SYSTEM};
use burnout_layout::ntfs::{format, Formatted, NewFile, NtfsOptions, Run, Times, CLUSTER};
use burnout_layout::{
    copy_to_fat32, format_fat32, mbr_with, verify_fat32, Fat32Options, Manifest, MbrPartition,
    TYPE_FAT32, TYPE_NTFS,
};
use burnout_wim::sha1::{Digest, Sha1};
use burnout_wim::{parse_metadata, read_blobs, Arch, Blob, BlobReader, Wim};

pub use burnout_layout::bcd::Firmware;

/// The first sector of the system partition, and its length.
pub const EFI_FIRST_SECTOR: u64 = 2048;
pub const EFI_SECTORS: u64 = 300 * 2048;
/// The first sector of the Windows partition.
pub const WINDOWS_FIRST_SECTOR: u64 = 512 * 2048;
/// The bytes at the end of the drive that no partition takes. The copy of
/// the GPT goes there, and for an MBR they go to zero, so no old copy of a
/// GPT stays.
const TAIL_BYTES: u64 = 1024 * 1024;
/// A MiB.
const MIB: u64 = 1024 * 1024;
/// The unit of the constants of the layout. A drive has sectors of 512 or
/// 4096 bytes, and the layout is the same in bytes on both.
const SECTOR: u32 = 512;
/// The time on the new volumes: 2025-11-11, in the units of NTFS and of
/// the registry.
const TIME: u64 = 134_070_000_000_000_000;

/// The attributes of Windows that a file keeps on the new volume. Sparse,
/// compressed and encrypted need attributes of their own, which the writer
/// does not make yet.
const KEPT: u32 = 0x0001 | 0x0002 | 0x0004 | 0x0010 | 0x0020 | 0x0080 | 0x0100 | 0x1000 | 0x2000;

/// One stream of the edition and where it goes.
#[derive(Clone, Debug)]
struct Fill {
    /// The offset of its resource in the WIM file, so that the streams go
    /// in the order of the file.
    offset: u64,
    hash: Digest,
    /// The file in the list, and the named stream of the file, or the data
    /// of the file when there is none.
    file: usize,
    stream: Option<usize>,
}

/// Everything that goes onto the drive, worked out before the first write.
#[derive(Debug)]
pub struct ToGo {
    /// The name of the edition, as a person reads it.
    pub edition: String,
    /// Files and directories, and the names after the first of each file.
    pub files: usize,
    pub links: usize,
    /// The bytes of the streams that go onto the Windows partition.
    pub stream_bytes: u64,
    /// The boot files on the system partition, without the BCD store.
    pub boot_files: usize,
    /// The firmware that starts the drive.
    pub firmware: Firmware,
    drive_bytes: u64,
    /// The sector of the drive: 512 or 4096.
    sector_bytes: u32,
    windows_bytes: u64,
    fills: Vec<Fill>,
    sizes: HashMap<Digest, u64>,
    ntfs: Formatted,
    boot: MemorySource,
    table: Table,
    /// The serial number of the FAT32 volume.
    serial: u32,
}

/// The partition table, as bytes for the start of the drive and bytes for
/// its end.
#[derive(Clone, Debug)]
struct Table {
    head: Vec<u8>,
    tail: Vec<u8>,
    tail_byte: u64,
}

/// Written to the drive: the files of the EFI system partition, for the
/// check.
#[derive(Debug)]
pub struct Written {
    efi: Manifest,
}

fn image_error(name: &str, detail: impl std::fmt::Display) -> Error {
    Error::Image {
        path: name.to_string(),
        detail: detail.to_string(),
    }
}

/// 16 bytes for a GUID, from a seed and a number. The GUIDs of one drive
/// differ from those of every other drive when the seeds differ.
fn new_guid(seed: &str, n: u8) -> [u8; 16] {
    let d = burnout_core::sha256(format!("{seed}/{n}").as_bytes());
    let mut g: [u8; 16] = d.as_bytes()[..16].try_into().expect("16 bytes");
    // Version 4 and the variant of RFC 4122, as a random GUID has them.
    g[7] = (g[7] & 0x0F) | 0x40;
    g[8] = (g[8] & 0x3F) | 0x80;
    g
}

/// The smallest drive that holds `edition_bytes` of files, with room for
/// the metadata of NTFS. An estimate: the layout itself is the proof.
pub fn needed_bytes(edition_bytes: u64) -> u64 {
    WINDOWS_FIRST_SECTOR * u64::from(SECTOR) + edition_bytes + edition_bytes / 10 + TAIL_BYTES
}

/// Work out the drive for edition `edition`, the position of the edition in
/// the install image counted from 1, for `firmware`, on a drive of
/// `drive_bytes` with sectors of `sector_bytes`. `seed` makes the GUIDs and
/// the disk signature of the drive.
// Each argument is a separate fact about the drive or the image.
#[allow(clippy::too_many_arguments)]
pub fn plan<R: Read + Seek>(
    wim_file: &mut R,
    name: &str,
    wim: &Wim,
    edition: usize,
    drive_bytes: u64,
    sector_bytes: u32,
    seed: &str,
    firmware: Firmware,
) -> Result<ToGo> {
    match (sector_bytes, firmware) {
        (512, _) | (4096, Firmware::Uefi) => {}
        (4096, Firmware::Bios) => return Err(Error::BiosSectorSize { sector_bytes }),
        _ => return Err(Error::SectorSize { got: sector_bytes }),
    }
    let sector = u64::from(sector_bytes);
    let info = wim
        .editions
        .get(edition.wrapping_sub(1))
        .ok_or_else(|| image_error(name, format!("the install image has no edition {edition}")))?;
    if let Some(total) = info.total_bytes {
        if drive_bytes < needed_bytes(total) {
            return Err(Error::NeedsLargerDrive {
                needed_bytes: needed_bytes(total),
                drive_bytes,
            });
        }
    }
    let blobs = read_blobs(&mut *wim_file, &wim.header, name)?;
    let by_hash: HashMap<Digest, &Blob> = blobs.iter().map(|b| (b.hash, b)).collect();
    let mut streams = BlobReader::new();
    let mut metas: Vec<&Blob> = blobs.iter().filter(|b| b.is_metadata()).collect();
    metas.sort_by_key(|b| b.resource.offset);
    let meta = metas.get(edition - 1).ok_or_else(|| {
        image_error(
            name,
            format!("the install image has no tree for edition {edition}"),
        )
    })?;
    let bytes = streams.read(&mut *wim_file, &wim.header, meta, name)?;
    let tree = parse_metadata(&bytes).map_err(|e| image_error(name, e))?;

    // The new files, in the order of the tree. A hard link becomes a
    // second name of the file that it links to.
    let mut list: Vec<NewFile> = Vec::new();
    let mut index_of: HashMap<&str, usize> = HashMap::new();
    let mut by_group: HashMap<u64, usize> = HashMap::new();
    let mut fills: Vec<Fill> = Vec::new();
    let size_of = |h: &Digest| by_hash.get(h).map(|b| b.bytes());
    for d in tree.entries.iter().skip(1) {
        let (parent_path, leaf) = d.path.rsplit_once('/').unwrap_or(("", &d.path));
        let parent = if parent_path.is_empty() {
            None
        } else {
            Some(
                *index_of
                    .get(parent_path)
                    .ok_or_else(|| image_error(name, format!("{} has no parent", d.path)))?,
            )
        };
        if d.hard_link_group != 0 && !d.is_directory() {
            if let Some(&first) = by_group.get(&d.hard_link_group) {
                list[first].links.push((parent, leaf.to_string()));
                continue;
            }
        }
        let mut f = NewFile {
            parent,
            name: leaf.to_string(),
            directory: d.is_directory(),
            size: 0,
            attributes: d.attributes & KEPT,
            times: Times {
                creation: d.creation_time,
                modification: d.last_write_time,
                record_change: d.last_write_time,
                access: d.last_access_time,
            },
            security: d.security_id.map(|s| s as usize),
            links: Vec::new(),
            reparse: None,
            streams: Vec::new(),
        };
        let data = d.data_hash().copied();
        let missing = || {
            image_error(
                name,
                format!("{} names a stream that the image does not hold", d.path),
            )
        };
        if let Some(tag) = d.reparse_tag {
            let body = match &data {
                Some(h) => {
                    let b = by_hash.get(h).ok_or_else(missing)?;
                    streams.read(&mut *wim_file, &wim.header, b, name)?
                }
                None => Vec::new(),
            };
            let mut rp = tag.to_le_bytes().to_vec();
            rp.extend_from_slice(&(body.len() as u16).to_le_bytes());
            rp.extend_from_slice(&[0, 0]);
            rp.extend_from_slice(&body);
            f.reparse = Some(rp);
        } else if let Some(h) = data {
            f.size = size_of(&h).ok_or_else(missing)?;
        }
        let i = list.len();
        if let (Some(h), None, false) = (data, d.reparse_tag, d.is_directory()) {
            if f.size > 0 {
                fills.push(Fill {
                    offset: by_hash[&h].resource.offset,
                    hash: h,
                    file: i,
                    stream: None,
                });
            }
        }
        for s in d.streams.iter().filter(|s| !s.name.is_empty()) {
            let size = if s.hash == [0; 20] {
                0
            } else {
                size_of(&s.hash).ok_or_else(missing)?
            };
            if size > 0 {
                fills.push(Fill {
                    offset: by_hash[&s.hash].resource.offset,
                    hash: s.hash,
                    file: i,
                    stream: Some(f.streams.len()),
                });
            }
            f.streams.push((s.name.clone(), size));
        }
        if f.directory {
            index_of.insert(&d.path, i);
        }
        if d.hard_link_group != 0 && !f.directory {
            by_group.insert(d.hard_link_group, i);
        }
        list.push(f);
    }
    fills.sort_by_key(|f| f.offset);

    let first = WINDOWS_FIRST_SECTOR * u64::from(SECTOR);
    if drive_bytes < first + TAIL_BYTES + 64 * 1024 * 1024 {
        return Err(Error::NeedsLargerDrive {
            needed_bytes: needed_bytes(0),
            drive_bytes,
        });
    }
    // Whole MiB, so the partition ends where it can on any drive. An MBR
    // counts the sectors of a partition in 32 bits.
    let mut windows_bytes = (drive_bytes - first - TAIL_BYTES) / MIB * MIB;
    if firmware == Firmware::Bios {
        windows_bytes = windows_bytes.min(u64::from(u32::MAX) * u64::from(SECTOR) / MIB * MIB);
    }
    let seed_serial = new_guid(seed, 6);
    let ntfs = format(
        windows_bytes,
        (WINDOWS_FIRST_SECTOR * u64::from(SECTOR) / sector) as u32,
        &NtfsOptions {
            sector_bytes,
            label: "WINDOWS".into(),
            serial: u64::from_le_bytes(seed_serial[..8].try_into().expect("8 bytes")),
            time: TIME,
            // The first entry is the root itself, which is not in the list.
            root_security: tree.entries[0].security_id.map(|s| s as usize),
        },
        &list,
        &tree.security,
    )
    .map_err(|e| image_error(name, format!("the edition does not fit on NTFS: {e}")))?;

    // A drive for a BIOS also gets the files that UEFI starts, so one drive
    // starts through either firmware.
    let sets: Vec<BootFiles> = match firmware {
        Firmware::Uefi => vec![BootFiles::of(Firmware::Uefi, info.arch)],
        Firmware::Bios => vec![
            BootFiles::of(Firmware::Bios, info.arch),
            BootFiles::of(Firmware::Uefi, info.arch),
        ],
    };
    let mut boot = MemorySource::new();
    let mut boot_files = 0;
    for set in &sets {
        let mut manager = false;
        for d in &tree.entries {
            let Some(dest) = set.place(&d.path) else {
                continue;
            };
            if d.is_directory() {
                boot.add_dir(&dest)?;
                continue;
            }
            let bytes = match d.data_hash() {
                Some(h) => {
                    let b = by_hash
                        .get(h)
                        .ok_or_else(|| image_error(name, format!("{} names no stream", d.path)))?;
                    streams.read(&mut *wim_file, &wim.header, b, name)?
                }
                None => Vec::new(),
            };
            if d.path.eq_ignore_ascii_case(set.manager) {
                manager = true;
                if let Some(again) = set.manager_again {
                    boot.add_file(again, bytes.clone())?;
                }
            }
            boot.add_file(&dest, bytes)?;
            boot_files += 1;
        }
        if !manager {
            return Err(image_error(
                name,
                format!(
                    "edition {edition} has no {}, so {} cannot start a drive of it",
                    set.manager.replace('/', "\\"),
                    match set.firmware {
                        Firmware::Uefi => "UEFI",
                        Firmware::Bios => "a BIOS",
                    }
                ),
            ));
        }
    }
    let (disk_id, efi_id, windows_id) = (new_guid(seed, 1), new_guid(seed, 2), new_guid(seed, 3));
    // A disk signature of zero means none to Windows.
    let signature = u32::from_le_bytes(disk_id[..4].try_into().expect("4 bytes")).max(1);
    let (system, windows) = match firmware {
        Firmware::Uefi => (
            Device::Gpt {
                disk: disk_id,
                partition: efi_id,
            },
            Device::Gpt {
                disk: disk_id,
                partition: windows_id,
            },
        ),
        Firmware::Bios => (
            Device::Mbr {
                signature,
                first_byte: EFI_FIRST_SECTOR * u64::from(SECTOR),
            },
            Device::Mbr {
                signature,
                first_byte: first,
            },
        ),
    };
    let locale = if info.default_language.is_empty() {
        "en-US".to_string()
    } else {
        info.default_language.clone()
    };
    for set in &sets {
        let store = store_bytes(
            &BcdDrive {
                firmware: set.firmware,
                system,
                windows,
                loader: new_guid(seed, 4),
                resume: new_guid(seed, 5),
                description: info.shown_name().to_string(),
                locale: locale.clone(),
            },
            TIME,
        )
        .map_err(|e| image_error(name, format!("the BCD store: {e}")))?;
        boot.add_file(set.store, store)?;
    }
    let table = match firmware {
        Firmware::Uefi => {
            let g = gpt_for(
                drive_bytes,
                sector_bytes,
                disk_id,
                efi_id,
                windows_id,
                windows_bytes,
            )
            .map_err(|e| image_error(name, e))?;
            Table {
                head: g.head,
                tail: g.tail,
                tail_byte: g.tail_sector * sector,
            }
        }
        Firmware::Bios => {
            let mbr = mbr_with(
                &[
                    MbrPartition {
                        first_sector: EFI_FIRST_SECTOR as u32,
                        sectors: EFI_SECTORS as u32,
                        kind: TYPE_FAT32,
                        active: true,
                    },
                    MbrPartition {
                        first_sector: WINDOWS_FIRST_SECTOR as u32,
                        sectors: (windows_bytes / u64::from(SECTOR)) as u32,
                        kind: TYPE_NTFS,
                        active: false,
                    },
                ],
                signature,
            );
            // The MBR, and zeros up to the system partition and over the
            // last MiB, so no old GPT stays at either end.
            let mut head = vec![0u8; (EFI_FIRST_SECTOR * u64::from(SECTOR)) as usize];
            head[..512].copy_from_slice(&mbr);
            Table {
                head,
                tail: vec![0u8; TAIL_BYTES as usize],
                tail_byte: drive_bytes - TAIL_BYTES,
            }
        }
    };

    let sizes = fills
        .iter()
        .map(|f| (f.hash, by_hash[&f.hash].bytes()))
        .collect::<HashMap<_, _>>();
    let stream_bytes = fills.iter().map(|f| sizes[&f.hash]).sum();
    let links = list.iter().map(|f| f.links.len()).sum();
    Ok(ToGo {
        edition: info.shown_name().to_string(),
        files: list.len(),
        links,
        stream_bytes,
        boot_files,
        firmware,
        drive_bytes,
        sector_bytes,
        windows_bytes,
        fills,
        sizes,
        ntfs,
        boot,
        table,
        serial: u32::from_le_bytes(disk_id[..4].try_into().expect("4 bytes")),
    })
}

/// Where the boot files of an edition go on the system partition.
struct BootFiles {
    /// The firmware that starts these files.
    firmware: Firmware,
    /// Directories of the edition, and the directory that each goes to.
    places: &'static [(&'static str, &'static str)],
    /// Files of the edition that go to a place of their own.
    files: &'static [(&'static str, &'static str)],
    /// The boot manager, which the drive cannot start without.
    manager: &'static str,
    /// A second place for the boot manager: the file that UEFI starts.
    manager_again: Option<&'static str>,
    /// The BCD store.
    store: &'static str,
}

impl BootFiles {
    /// As bcdboot copies them, measured on 2026-11-11.
    fn of(firmware: Firmware, arch: Option<Arch>) -> BootFiles {
        match firmware {
            Firmware::Uefi => BootFiles {
                firmware,
                places: &[
                    ("windows/boot/efi/", "EFI/Microsoft/Boot/"),
                    ("windows/boot/fonts/", "EFI/Microsoft/Boot/Fonts/"),
                ],
                files: &[],
                manager: "Windows/Boot/EFI/bootmgfw.efi",
                manager_again: Some(if arch == Some(Arch::Arm64) {
                    "EFI/Boot/BOOTAA64.EFI"
                } else {
                    "EFI/Boot/BOOTX64.EFI"
                }),
                store: "EFI/Microsoft/Boot/BCD",
            },
            Firmware::Bios => BootFiles {
                firmware,
                places: &[
                    ("windows/boot/pcat/", "Boot/"),
                    ("windows/boot/fonts/", "Boot/Fonts/"),
                    ("windows/boot/resources/", "Boot/Resources/"),
                ],
                files: &[
                    ("windows/boot/pcat/bootmgr", "bootmgr"),
                    ("windows/boot/pcat/bootnxt", "BOOTNXT"),
                ],
                manager: "Windows/Boot/PCAT/bootmgr",
                manager_again: None,
                store: "Boot/BCD",
            },
        }
    }

    /// The place of `path` of the edition on the system partition, or none.
    fn place(&self, path: &str) -> Option<String> {
        let lower = path.to_ascii_lowercase();
        if let Some((_, to)) = self.files.iter().find(|(from, _)| *from == lower) {
            return Some(to.to_string());
        }
        self.places.iter().find_map(|(from, to)| {
            lower
                .strip_prefix(from)
                .filter(|rest| !rest.is_empty())
                .map(|rest| format!("{to}{}", &path[path.len() - rest.len()..]))
        })
    }
}

fn gpt_for(
    drive_bytes: u64,
    sector_bytes: u32,
    disk: [u8; 16],
    efi: [u8; 16],
    windows: [u8; 16],
    windows_bytes: u64,
) -> std::result::Result<burnout_layout::gpt::Gpt, String> {
    // The layout in bytes, counted in the sectors of the drive.
    let to_drive = |sectors: u64| sectors * u64::from(SECTOR) / u64::from(sector_bytes);
    gpt(
        drive_bytes / u64::from(sector_bytes),
        sector_bytes,
        disk,
        &[
            GptPartition {
                kind: EFI_SYSTEM,
                id: efi,
                first: to_drive(EFI_FIRST_SECTOR),
                last: to_drive(EFI_FIRST_SECTOR + EFI_SECTORS) - 1,
                name: "EFI system partition".to_string(),
            },
            GptPartition {
                kind: BASIC_DATA,
                id: windows,
                first: to_drive(WINDOWS_FIRST_SECTOR),
                last: (to_drive(WINDOWS_FIRST_SECTOR) + windows_bytes / u64::from(sector_bytes))
                    - 1,
                name: "Windows".to_string(),
            },
        ],
    )
}

impl ToGo {
    /// The size of the Windows partition.
    pub fn windows_bytes(&self) -> u64 {
        self.windows_bytes
    }

    /// The bytes that `write` puts on the drive and `verify` reads back,
    /// for a bar of progress.
    pub fn total_bytes(&self) -> u64 {
        self.stream_bytes
            + self
                .ntfs
                .writes
                .iter()
                .map(|(_, b)| b.len() as u64)
                .sum::<u64>()
    }
}

/// Where the bytes of a stream are in the image: the place of its solid
/// resources and its place in them, or the place of its own resource.
fn place_in_image(blob: &Blob) -> (u64, u64) {
    match &blob.solid {
        Some(run) => (run.first().map_or(0, |r| r.offset), blob.resource.offset),
        None => (blob.resource.offset, 0),
    }
}

/// Write the drive: the GPT, the EFI system partition with its files, and
/// the NTFS partition with every stream of the edition. `tally` hears the
/// bytes of each piece as it goes out.
pub fn write<T: BlockTarget, R: Read + Seek>(
    drive: &mut T,
    plan: &ToGo,
    wim_file: &mut R,
    wim: &Wim,
    name: &str,
    progress: &mut dyn Progress,
) -> Result<Written> {
    if drive.logical_sector_size() != plan.sector_bytes {
        return Err(Error::SectorSize {
            got: drive.logical_sector_size(),
        });
    }
    if drive.length() != plan.drive_bytes {
        return Err(Error::DriveChanged {
            wanted: format!("a drive of {} bytes", plan.drive_bytes),
            found: format!("a drive of {} bytes", drive.length()),
        });
    }
    let table = &plan.table;
    progress.report(ProgressEvent::Start {
        stage: Stage::Write,
        total_bytes: Some(plan.total_bytes()),
    });
    let mut done = 0;
    let mut tally = |n: u64| {
        done += n;
        progress.report(ProgressEvent::Advance {
            stage: Stage::Write,
            bytes_done: done,
        });
    };
    {
        let mut io = SectorIo::new(&mut *drive);
        io.seek(SeekFrom::Start(0))?;
        io.write_all(&table.head)?;
        io.seek(SeekFrom::Start(table.tail_byte))?;
        io.write_all(&table.tail)?;
        io.flush()?;
    }

    let efi = efi_window(drive)?;
    format_fat32(
        efi,
        &Fat32Options {
            label: "SYSTEM",
            serial: plan.serial,
            first_sector: (EFI_FIRST_SECTOR * u64::from(SECTOR) / u64::from(plan.sector_bytes))
                as u32,
        },
    )?;
    let manifest = copy_to_fat32(efi_window(drive)?, &plan.boot)?;

    let base = WINDOWS_FIRST_SECTOR * u64::from(SECTOR);
    let mut io = SectorIo::new(Window::new(&mut *drive, base, plan.windows_bytes)?);
    for (at, bytes) in &plan.ntfs.writes {
        io.seek(SeekFrom::Start(*at))?;
        io.write_all(bytes)?;
        tally(bytes.len() as u64);
    }
    let by_hash: HashMap<Digest, Blob> = read_blobs(&mut *wim_file, &wim.header, name)?
        .into_iter()
        .map(|b| (b.hash, b))
        .collect();
    // The streams go in the order of the image, and not of the tree. A
    // solid resource then gives each of its chunks once, and the reads go
    // forwards through the file.
    let mut fills: Vec<&Fill> = plan.fills.iter().collect();
    fills.sort_by_key(|f| place_in_image(&by_hash[&f.hash]));
    let mut streams = BlobReader::new();
    for fill in fills {
        let run = run_of(plan, fill)
            .ok_or_else(|| image_error(name, "a stream with bytes has no clusters"))?;
        io.seek(SeekFrom::Start(run.lcn.expect("a placed run") * CLUSTER))?;
        let blob = &by_hash[&fill.hash];
        streams.copy(&mut *wim_file, &wim.header, blob, name, &mut io)?;
        tally(blob.bytes());
    }
    io.flush()?;
    drop(io);
    // A byte count that reached the size of the edition is not a finished
    // write, so the flush comes first and the end of the write after it.
    progress.report(ProgressEvent::Start {
        stage: Stage::Flush,
        total_bytes: None,
    });
    drive.sync()?;
    progress.report(ProgressEvent::Done {
        stage: Stage::Flush,
        bytes_done: done,
    });
    progress.report(ProgressEvent::Done {
        stage: Stage::Write,
        bytes_done: done,
    });
    Ok(Written { efi: manifest })
}

fn efi_window<T: BlockTarget>(drive: &mut T) -> Result<Window<&mut T>> {
    Window::new(
        drive,
        EFI_FIRST_SECTOR * u64::from(SECTOR),
        EFI_SECTORS * u64::from(SECTOR),
    )
}

fn run_of(plan: &ToGo, fill: &Fill) -> Option<Run> {
    match fill.stream {
        None => plan.ntfs.placements[fill.file],
        Some(s) => plan.ntfs.stream_placements[fill.file][s],
    }
}

/// Read the drive back: each file of the EFI system partition through a new
/// mount, each block of NTFS metadata, and each stream of the edition
/// against the SHA-1 that the install image names for it.
pub fn verify<T: BlockTarget>(
    drive: &mut T,
    plan: &ToGo,
    written: &Written,
    progress: &mut dyn Progress,
) -> Result<()> {
    let table = &plan.table;
    let mut head = vec![0u8; table.head.len()];
    drive.seek(SeekFrom::Start(0))?;
    drive.read_exact(&mut head)?;
    let mut tail = vec![0u8; table.tail.len()];
    drive.seek(SeekFrom::Start(table.tail_byte))?;
    drive.read_exact(&mut tail)?;
    if head != table.head || tail != table.tail {
        return Err(Error::VolumeDiffers {
            path: "the partition table".to_string(),
            detail: "the drive does not hold the table that Burnout wrote".to_string(),
        });
    }
    progress.report(ProgressEvent::Start {
        stage: Stage::Verify,
        total_bytes: Some(plan.total_bytes()),
    });
    let mut done = 0;
    let mut tally = |n: u64| {
        done += n;
        progress.report(ProgressEvent::Advance {
            stage: Stage::Verify,
            bytes_done: done,
        });
    };
    verify_fat32(efi_window(drive)?, &written.efi)?;
    let base = WINDOWS_FIRST_SECTOR * u64::from(SECTOR);
    let mut io = SectorIo::new(Window::new(&mut *drive, base, plan.windows_bytes)?);
    for (at, bytes) in &plan.ntfs.writes {
        let mut back = vec![0u8; bytes.len()];
        io.seek(SeekFrom::Start(*at))?;
        io.read_exact(&mut back)?;
        if &back != bytes {
            return Err(Error::VolumeDiffers {
                path: "the NTFS metadata".to_string(),
                detail: format!(
                    "the {} bytes at byte {at} of the partition differ",
                    bytes.len()
                ),
            });
        }
        tally(bytes.len() as u64);
    }
    let mut buffer = vec![0u8; 1024 * 1024];
    for fill in &plan.fills {
        let run = run_of(plan, fill).expect("write placed it");
        io.seek(SeekFrom::Start(run.lcn.expect("a placed run") * CLUSTER))?;
        let mut left = plan.sizes[&fill.hash];
        let mut sha = Sha1::new();
        while left > 0 {
            let n = left.min(buffer.len() as u64) as usize;
            io.read_exact(&mut buffer[..n])?;
            sha.update(&buffer[..n]);
            left -= n as u64;
            tally(n as u64);
        }
        if sha.finish() != fill.hash {
            return Err(Error::VolumeDiffers {
                path: format!(
                    "the stream at cluster {} of the NTFS partition",
                    run.lcn.unwrap_or(0)
                ),
                detail: format!(
                    "its SHA-1 is not {}, which the install image names",
                    burnout_wim::sha1::hex(&fill.hash)
                ),
            });
        }
    }
    drop(io);
    progress.report(ProgressEvent::Done {
        stage: Stage::Verify,
        bytes_done: done,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use burnout_core::{
        read_table, FileSource, FileTarget, PartitionType, Silent, TableKind, TreePath,
    };
    use burnout_layout::mbr_with;
    use std::fs::File;
    use std::path::PathBuf;

    const MIB: u64 = 1024 * 1024;

    fn fixture(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("../burnout-wim/tests/data/{name}"))
    }

    /// A sparse file of `bytes` as the drive, which the test removes.
    struct Drive(PathBuf);

    impl Drive {
        fn new(test: &str, bytes: u64) -> (Drive, FileTarget) {
            Drive::with_sectors(test, bytes, 512)
        }

        fn with_sectors(test: &str, bytes: u64, sector: u32) -> (Drive, FileTarget) {
            let path = std::env::temp_dir()
                .join(format!("burnout-to-go-{test}-{}.img", std::process::id()));
            let target = FileTarget::create(&path, bytes, sector).unwrap();
            (Drive(path), target)
        }
    }

    impl Drop for Drive {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn open(name: &str) -> (File, Wim) {
        let path = fixture(name);
        let wim = burnout_wim::read_wim(File::open(&path).unwrap(), name).unwrap();
        (File::open(&path).unwrap(), wim)
    }

    #[test]
    fn a_drive_reads_back_with_its_table_its_boot_files_and_each_stream() {
        let (mut file, wim) = open("to-go.wim");
        let bytes = 600 * MIB;
        let plan = plan(
            &mut file,
            "to-go.wim",
            &wim,
            1,
            bytes,
            512,
            "test",
            Firmware::Uefi,
        )
        .unwrap();
        // Windows, Boot, EFI, en-US, Fonts, PCAT, en-US, Resources,
        // System32, drivers, and the nine files. The second name of
        // notepad.exe is a link.
        assert_eq!((plan.files, plan.links), (19, 1));
        assert_eq!(plan.boot_files, 3);
        let (_keep, mut drive) = Drive::new("reads-back", bytes);
        let written = write(&mut drive, &plan, &mut file, &wim, "to-go.wim", &mut Silent).unwrap();
        verify(&mut drive, &plan, &written, &mut Silent).unwrap();

        let mut head = vec![0u8; MIB as usize];
        drive.seek(SeekFrom::Start(0)).unwrap();
        drive.read_exact(&mut head).unwrap();
        let table = read_table(&head, 512, bytes).unwrap().unwrap();
        assert_eq!(table.kind, TableKind::Gpt);
        assert_eq!(table.partitions.len(), 2);
        assert_eq!(table.partitions[0].first_byte, MIB);
        assert_eq!(table.partitions[0].bytes, 300 * MIB);
        assert!(table.partitions[0]
            .kind
            .describe()
            .starts_with("EFI system"));
        assert_eq!(table.partitions[1].first_byte, 512 * MIB);
        assert_eq!(table.partitions[1].bytes, 87 * MIB);
        let PartitionType::Gpt { name, .. } = &table.partitions[1].kind else {
            panic!("a GPT partition")
        };
        assert_eq!(name, "Windows");

        // The NTFS boot sector of the Windows partition.
        let mut boot = vec![0u8; 512];
        drive.seek(SeekFrom::Start(512 * MIB)).unwrap();
        drive.read_exact(&mut boot).unwrap();
        assert_eq!(&boot[3..11], b"NTFS    ");
    }

    #[test]
    fn a_drive_with_sectors_of_4096_bytes_reads_back_in_its_own_sectors() {
        let (mut file, wim) = open("to-go.wim");
        let bytes = 600 * MIB;
        let plan = plan(
            &mut file,
            "to-go.wim",
            &wim,
            1,
            bytes,
            4096,
            "test",
            Firmware::Uefi,
        )
        .unwrap();
        let (_keep, mut drive) = Drive::with_sectors("4096", bytes, 4096);
        let written = write(&mut drive, &plan, &mut file, &wim, "to-go.wim", &mut Silent).unwrap();
        verify(&mut drive, &plan, &written, &mut Silent).unwrap();

        let mut head = vec![0u8; MIB as usize];
        drive.seek(SeekFrom::Start(0)).unwrap();
        drive.read_exact(&mut head).unwrap();
        assert_eq!(&head[4096..4104], b"EFI PART", "the header in sector 1");
        let table = read_table(&head, 4096, bytes).unwrap().unwrap();
        assert_eq!(table.kind, TableKind::Gpt);
        assert_eq!(table.partitions[0].first_byte, MIB);
        assert_eq!(table.partitions[0].bytes, 300 * MIB);
        assert_eq!(table.partitions[1].first_byte, 512 * MIB);
        assert_eq!(table.partitions[1].bytes, 87 * MIB);

        // Each boot sector counts in sectors of 4096 bytes.
        let mut sector = vec![0u8; 4096];
        drive.seek(SeekFrom::Start(MIB)).unwrap();
        drive.read_exact(&mut sector).unwrap();
        assert_eq!(u16::from_le_bytes([sector[11], sector[12]]), 4096, "FAT32");
        assert_eq!(u32::from_le_bytes(sector[28..32].try_into().unwrap()), 256);
        drive.seek(SeekFrom::Start(512 * MIB)).unwrap();
        drive.read_exact(&mut sector).unwrap();
        assert_eq!(&sector[3..11], b"NTFS    ");
        assert_eq!(u16::from_le_bytes([sector[11], sector[12]]), 4096, "NTFS");
        assert_eq!(
            u32::from_le_bytes(sector[28..32].try_into().unwrap()),
            512 * 256
        );

        // A drive of other sectors than the plan is refused before a write.
        let (_other, mut small) = Drive::new("4096-other", bytes);
        let e = write(&mut small, &plan, &mut file, &wim, "to-go.wim", &mut Silent).unwrap_err();
        assert!(matches!(e, Error::SectorSize { got: 512 }), "{e}");
    }

    #[test]
    fn a_drive_for_a_bios_with_sectors_of_4096_bytes_is_refused() {
        let (mut file, wim) = open("to-go.wim");
        let e = plan(
            &mut file,
            "to-go.wim",
            &wim,
            1,
            600 * MIB,
            4096,
            "test",
            Firmware::Bios,
        )
        .unwrap_err();
        assert!(
            matches!(e, Error::BiosSectorSize { sector_bytes: 4096 }),
            "{e}"
        );
        assert!(e.to_string().contains("Leave out --bios"), "{e}");
    }

    #[test]
    fn a_drive_for_a_bios_has_an_mbr_with_burnout_code_and_an_active_system_partition() {
        let (mut file, wim) = open("to-go.wim");
        let bytes = 600 * MIB;
        let plan = plan(
            &mut file,
            "to-go.wim",
            &wim,
            1,
            bytes,
            512,
            "test",
            Firmware::Bios,
        )
        .unwrap();
        // For a BIOS: bootmgr, BOOTNXT, the language file of PCAT, the font
        // and bootres.dll. For UEFI: the three files of the drive for UEFI.
        assert_eq!(plan.boot_files, 5 + 3);
        // Each firmware has its own store, and both name the partitions of
        // the MBR.
        let signature =
            |plan: &ToGo| u32::from_le_bytes(plan.table.head[440..444].try_into().unwrap());
        let windows = burnout_layout::bcd::device_element(&Device::Mbr {
            signature: signature(&plan),
            first_byte: 512 * MIB,
        });
        for store in ["Boot/BCD", "EFI/Microsoft/Boot/BCD"] {
            let mut bytes = Vec::new();
            plan.boot
                .open(&TreePath::new(store).unwrap())
                .unwrap()
                .read_to_end(&mut bytes)
                .unwrap();
            assert!(
                bytes.windows(windows.len()).any(|w| w == windows),
                "{store} names the Windows partition of the MBR"
            );
        }
        let (_keep, mut drive) = Drive::new("bios", bytes);
        // An old GPT at both ends, as a drive of Windows To Go for UEFI
        // leaves it.
        let uefi = super::plan(
            &mut file,
            "to-go.wim",
            &wim,
            1,
            bytes,
            512,
            "old",
            Firmware::Uefi,
        )
        .unwrap();
        write(&mut drive, &uefi, &mut file, &wim, "to-go.wim", &mut Silent).unwrap();

        let written = write(&mut drive, &plan, &mut file, &wim, "to-go.wim", &mut Silent).unwrap();
        verify(&mut drive, &plan, &written, &mut Silent).unwrap();

        let mut head = vec![0u8; MIB as usize];
        drive.seek(SeekFrom::Start(0)).unwrap();
        drive.read_exact(&mut head).unwrap();
        assert_eq!(
            &head[..440],
            &mbr_with(&[], 0)[..440],
            "the boot code of Burnout"
        );
        assert_eq!(head[446], 0x80, "partition 1 is active");
        assert!(head[512..].iter().all(|&b| b == 0), "no GPT header stays");
        let table = read_table(&head, 512, bytes).unwrap().unwrap();
        assert_eq!(table.kind, TableKind::Mbr);
        assert_eq!(table.partitions.len(), 2);
        assert_eq!(table.partitions[0].first_byte, MIB);
        assert_eq!(table.partitions[1].first_byte, 512 * MIB);
        let mut last = vec![0u8; MIB as usize];
        drive.seek(SeekFrom::Start(bytes - MIB)).unwrap();
        drive.read_exact(&mut last).unwrap();
        assert!(last.iter().all(|&b| b == 0), "no copy of a GPT stays");
        let paths: Vec<String> = written
            .efi
            .files
            .iter()
            .map(|f| f.path.to_string())
            .collect();
        for path in [
            "bootmgr",
            "Boot/BCD",
            "EFI/Boot/BOOTX64.EFI",
            "EFI/Microsoft/Boot/BCD",
        ] {
            assert!(paths.iter().any(|p| p == path), "{path} is on partition 1");
        }

        // The FAT32 boot sector of partition 1 carries code, and the
        // NTFS boot sector counts its hidden sectors from 512 MiB.
        let mut sector = vec![0u8; 512];
        drive.seek(SeekFrom::Start(MIB)).unwrap();
        drive.read_exact(&mut sector).unwrap();
        assert_eq!(&sector[82..90], b"FAT32   ");
        assert_ne!(&sector[90..100], &[0u8; 10][..]);
        drive.seek(SeekFrom::Start(512 * MIB)).unwrap();
        drive.read_exact(&mut sector).unwrap();
        assert_eq!(&sector[3..11], b"NTFS    ");
        assert_eq!(
            u32::from_le_bytes(sector[28..32].try_into().unwrap()),
            512 * 2048
        );
    }

    #[test]
    fn an_edition_without_the_boot_manager_of_a_bios_is_refused_for_a_bios() {
        let (mut file, wim) = open("lzx-32k.wim");
        let e = plan(
            &mut file,
            "lzx-32k.wim",
            &wim,
            1,
            600 * MIB,
            512,
            "test",
            Firmware::Bios,
        )
        .unwrap_err();
        let text = e.to_string();
        assert!(text.contains("Windows\\Boot\\PCAT\\bootmgr"), "{text}");
        assert!(text.contains("a BIOS"), "{text}");
    }

    #[test]
    fn a_changed_byte_of_a_stream_fails_the_check() {
        let (mut file, wim) = open("to-go.wim");
        let bytes = 600 * MIB;
        let plan = plan(
            &mut file,
            "to-go.wim",
            &wim,
            1,
            bytes,
            512,
            "test",
            Firmware::Uefi,
        )
        .unwrap();
        let (_keep, mut drive) = Drive::new("changed", bytes);
        let written = write(&mut drive, &plan, &mut file, &wim, "to-go.wim", &mut Silent).unwrap();
        let last = plan.fills.last().unwrap();
        let run = run_of(&plan, last).unwrap();
        let at = 512 * MIB + run.lcn.unwrap() * CLUSTER;
        let mut sector = vec![0u8; 512];
        drive.seek(SeekFrom::Start(at)).unwrap();
        drive.read_exact(&mut sector).unwrap();
        sector[100] ^= 0xFF;
        drive.seek(SeekFrom::Start(at)).unwrap();
        drive.write_all(&sector).unwrap();
        let e = verify(&mut drive, &plan, &written, &mut Silent).unwrap_err();
        assert!(matches!(e, Error::VolumeDiffers { .. }), "{e}");
        assert!(e.to_string().contains("SHA-1"), "{e}");
    }

    #[test]
    fn an_edition_without_a_boot_manager_is_refused() {
        let (mut file, wim) = open("lzx-32k.wim");
        let e = plan(
            &mut file,
            "lzx-32k.wim",
            &wim,
            1,
            600 * MIB,
            512,
            "test",
            Firmware::Uefi,
        )
        .unwrap_err();
        assert!(e.to_string().contains("bootmgfw.efi"), "{e}");
    }

    #[test]
    fn a_drive_without_room_for_the_layout_is_refused() {
        let (mut file, wim) = open("to-go.wim");
        let e = plan(
            &mut file,
            "to-go.wim",
            &wim,
            1,
            520 * MIB,
            512,
            "test",
            Firmware::Uefi,
        )
        .unwrap_err();
        assert!(matches!(e, Error::NeedsLargerDrive { .. }), "{e}");
    }

    /// A self-relative descriptor of its own for each `n`: SYSTEM is the
    /// owner, and the DACL allows `n` to Everyone.
    fn descriptor(n: u32) -> Vec<u8> {
        let mut d = vec![1u8, 0, 0x04, 0x80];
        for at in [48u32, 0, 0, 20] {
            d.extend_from_slice(&at.to_le_bytes());
        }
        d.extend_from_slice(&[2, 0, 28, 0, 1, 0, 0, 0]);
        d.extend_from_slice(&[0, 0, 20, 0]);
        d.extend_from_slice(&n.to_le_bytes());
        d.extend_from_slice(&[1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]);
        d.extend_from_slice(&[1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0]);
        d
    }

    /// One entry of a tree: its name, its bytes or `None` for a directory,
    /// the index of its descriptor, and the entries inside it.
    struct Node(&'static str, Option<&'static [u8]>, i32, Vec<Node>);

    fn sha1(bytes: &[u8]) -> Digest {
        let mut sha = Sha1::new();
        sha.update(bytes);
        sha.finish()
    }

    /// Put the entries of `list` at the end of `m`, and then the entries
    /// inside each of them. The streams go into `streams`.
    fn put_entries(m: &mut Vec<u8>, list: &[Node], streams: &mut Vec<Vec<u8>>) {
        let mut starts = Vec::new();
        for Node(name, bytes, security, _) in list {
            let name: Vec<u8> = name.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
            let mut e = vec![0u8; 0x66];
            let attributes: u32 = if bytes.is_some() { 0x20 } else { 0x10 };
            e[0x08..0x0C].copy_from_slice(&attributes.to_le_bytes());
            e[0x0C..0x10].copy_from_slice(&security.to_le_bytes());
            if let Some(b) = bytes {
                e[0x40..0x54].copy_from_slice(&sha1(b));
                streams.push(b.to_vec());
            }
            e[0x64..0x66].copy_from_slice(&(name.len() as u16).to_le_bytes());
            if !name.is_empty() {
                e.extend_from_slice(&name);
                e.extend_from_slice(&[0, 0]);
            }
            let length = e.len() as u64;
            e[..8].copy_from_slice(&length.to_le_bytes());
            e.resize(e.len().div_ceil(8) * 8, 0);
            starts.push(m.len());
            m.extend_from_slice(&e);
        }
        m.extend_from_slice(&[0; 8]);
        for (Node(_, _, _, inside), start) in list.iter().zip(starts) {
            if !inside.is_empty() {
                let at = m.len() as u64;
                m[start + 0x10..start + 0x18].copy_from_slice(&at.to_le_bytes());
                put_entries(m, inside, streams);
            }
        }
    }

    /// A WIM file with no compression, with this root and `descriptors`.
    fn wim_of(root: Node, descriptors: &[Vec<u8>]) -> Vec<u8> {
        let mut meta = vec![0u8; 8];
        for d in descriptors {
            meta.extend_from_slice(&(d.len() as u64).to_le_bytes());
        }
        meta.extend(descriptors.iter().flatten());
        meta.resize(meta.len().div_ceil(8) * 8, 0);
        let total = meta.len() as u32;
        meta[..4].copy_from_slice(&total.to_le_bytes());
        meta[4..8].copy_from_slice(&(descriptors.len() as u32).to_le_bytes());
        let mut streams = Vec::new();
        put_entries(&mut meta, &[root], &mut streams);

        // The place and the size of a resource, with its flags.
        let place = |at: usize, bytes: usize, flags: u8| {
            let mut r = (bytes as u64).to_le_bytes().to_vec();
            r[7] = flags;
            r.extend_from_slice(&(at as u64).to_le_bytes());
            r.extend_from_slice(&(bytes as u64).to_le_bytes());
            r
        };
        let mut w = vec![0u8; 208];
        let mut table = Vec::new();
        for (bytes, flags) in streams.iter().map(|s| (s, 0)).chain([(&meta, 2)]) {
            table.extend_from_slice(&place(w.len(), bytes.len(), flags));
            table.extend_from_slice(&1u16.to_le_bytes());
            table.extend_from_slice(&1u32.to_le_bytes());
            table.extend_from_slice(&sha1(bytes));
            w.extend_from_slice(bytes);
        }
        let table_at = place(w.len(), table.len(), 2);
        w.extend_from_slice(&table);
        let xml: Vec<u8> = "\u{feff}<WIM><IMAGE INDEX=\"1\"><NAME>Test</NAME></IMAGE></WIM>"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let xml_at = place(w.len(), xml.len(), 0);
        w.extend_from_slice(&xml);
        w[..8].copy_from_slice(b"MSWIM\0\0\0");
        w[0x08..0x0C].copy_from_slice(&208u32.to_le_bytes());
        w[0x0C..0x10].copy_from_slice(&0x10d00u32.to_le_bytes());
        w[0x28..0x2C].copy_from_slice(&[1, 0, 1, 0]);
        w[0x2C..0x30].copy_from_slice(&1u32.to_le_bytes());
        w[0x30..0x48].copy_from_slice(&table_at);
        w[0x48..0x60].copy_from_slice(&xml_at);
        w
    }

    /// The names and the descriptors that an NTFS volume holds, read from
    /// its bytes with no code of the writer.
    fn descriptors_on(volume: &[u8]) -> HashMap<String, Vec<u8>> {
        let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]) as usize;
        let u32_at =
            |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
        let u64_at =
            |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap()) as usize;
        // The one run of an attribute that is not in its record.
        let run = |a: &[u8]| {
            let r = &a[u16_at(a, 0x20)..];
            let (n, m) = ((r[0] & 15) as usize, (r[0] >> 4) as usize);
            let number = |b: &[u8]| b.iter().rev().fold(0usize, |v, x| v << 8 | *x as usize);
            assert_eq!(r[1 + n + m], 0, "one run");
            let at = number(&r[1 + n..1 + n + m]) * 4096;
            &volume[at..at + u64_at(a, 0x30)]
        };
        let attributes = |n: usize, mft: &[u8]| {
            let mut r = mft[n * 1024..(n + 1) * 1024].to_vec();
            let mut out: Vec<(usize, Vec<u8>)> = Vec::new();
            if &r[..4] != b"FILE" {
                return out;
            }
            let usa = u16_at(&r, 4);
            for i in 1..3 {
                let kept = [r[usa + 2 * i], r[usa + 2 * i + 1]];
                r[i * 512 - 2..i * 512].copy_from_slice(&kept);
            }
            let mut at = u16_at(&r, 0x14);
            while u32_at(&r, at) != 0xFFFF_FFFF {
                let length = u32_at(&r, at + 4);
                out.push((u32_at(&r, at), r[at..at + length].to_vec()));
                at += length;
            }
            out
        };
        let table = u64_at(volume, 0x30) * 4096;
        let first = attributes(0, &volume[table..table + 1024]);
        let mft = run(&first.iter().find(|a| a.0 == 0x80).unwrap().1);
        let secure = attributes(9, mft);
        let sds = run(&secure.iter().find(|a| a.0 == 0x80).unwrap().1);
        let mut by_id = HashMap::new();
        let mut at = 0;
        while at + 20 <= sds.len() && u32_at(sds, at + 16) != 0 {
            let length = u32_at(sds, at + 16);
            by_id.insert(u32_at(sds, at + 4), sds[at + 20..at + length].to_vec());
            at += length.div_ceil(16) * 16;
        }
        let mut out = HashMap::new();
        for n in 0..mft.len() / 1024 {
            let all = attributes(n, mft);
            let value = |kind: usize| {
                let a = &all.iter().find(|a| a.0 == kind)?.1;
                Some(a[u16_at(a, 0x14)..].to_vec())
            };
            if let (Some(info), Some(name)) = (value(0x10), value(0x30)) {
                let units: Vec<u16> = name[0x42..0x42 + 2 * name[0x40] as usize]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                let name = String::from_utf16(&units).unwrap();
                out.insert(name, by_id[&u32_at(&info, 0x34)].clone());
            }
        }
        out
    }

    /// The descriptors on a drive of an edition whose root has the
    /// descriptor `root`.
    fn descriptors_of_drive(test: &str, root: i32) -> HashMap<String, Vec<u8>> {
        let file = |name, bytes, security| Node(name, Some(bytes), security, Vec::new());
        let efi = Node("EFI", None, 2, vec![file("bootmgfw.efi", b"manager", 1)]);
        let windows = Node(
            "Windows",
            None,
            1,
            vec![
                Node("Boot", None, 3, vec![efi]),
                file("regedit.exe", b"regedit", 4),
            ],
        );
        let all: Vec<Vec<u8>> = (0..5).map(|n| descriptor(0x0012_00A9 + n)).collect();
        let bytes = wim_of(Node("", None, root, vec![windows]), &all);
        let mut file = std::io::Cursor::new(bytes);
        let wim = burnout_wim::read_wim(&mut file, "test.wim").unwrap();
        let bytes = 600 * MIB;
        let plan = plan(
            &mut file,
            "test.wim",
            &wim,
            1,
            bytes,
            512,
            "test",
            Firmware::Uefi,
        )
        .unwrap();
        let (_keep, mut drive) = Drive::new(test, bytes);
        let written = write(&mut drive, &plan, &mut file, &wim, "test.wim", &mut Silent).unwrap();
        verify(&mut drive, &plan, &written, &mut Silent).unwrap();
        let mut volume = vec![0u8; plan.windows_bytes() as usize];
        drive.seek(SeekFrom::Start(512 * MIB)).unwrap();
        drive.read_exact(&mut volume).unwrap();
        descriptors_on(&volume)
    }

    #[test]
    fn each_file_and_the_root_get_the_descriptor_that_the_image_gives() {
        let on = descriptors_of_drive("descriptors", 0);
        for (name, n) in [
            ("Windows", 1),
            ("EFI", 2),
            ("Boot", 3),
            ("regedit.exe", 4),
            ("bootmgfw.efi", 1),
            (".", 0),
        ] {
            assert_eq!(on[name], descriptor(0x0012_00A9 + n), "{name}");
        }
    }

    #[test]
    fn a_root_with_no_descriptor_in_the_image_still_lets_a_user_read_it() {
        let on = descriptors_of_drive("no-descriptor", -1);
        // Read and execute for S-1-5-32-545, the users.
        let users = [
            0xA9, 0x00, 0x12, 0x00, 1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x21, 2, 0, 0,
        ];
        assert!(on["."].windows(users.len()).any(|w| w == users));
    }

    #[test]
    fn two_seeds_give_two_sets_of_guids() {
        assert_ne!(new_guid("a", 1), new_guid("b", 1));
        assert_ne!(new_guid("a", 1), new_guid("a", 2));
        let g = new_guid("a", 1);
        assert_eq!(g[7] >> 4, 4);
        assert_eq!(g[8] >> 6, 2);
    }
}
