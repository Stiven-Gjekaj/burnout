//! The security descriptors that the system files and the root directory of
//! a new volume get.
//!
//! A descriptor here is self-relative. The one of a system file has a
//! header, the DACL, the owner and the group, in that order, as format of
//! Windows 11 25H2 writes them.

/// LocalSystem, S-1-5-18.
const SYSTEM: &[u32] = &[18];
/// The group of administrators, S-1-5-32-544.
const ADMINISTRATORS: &[u32] = &[32, 544];
/// The group of users, S-1-5-32-545.
const USERS: &[u32] = &[32, 545];
/// Each account that signed in, S-1-5-11.
const AUTHENTICATED_USERS: &[u32] = &[11];

/// Read, and the rights that a read needs.
pub(crate) const READ: u32 = 0x0012_0089;
/// Read and write, without a change of the descriptor or the owner.
pub(crate) const READ_WRITE: u32 = 0x0012_019F;

/// The bytes of a SID in the NT authority, S-1-5-...
fn sid(subs: &[u32]) -> Vec<u8> {
    let mut b = vec![1, subs.len() as u8, 0, 0, 0, 0, 0, 5];
    for s in subs {
        b.extend_from_slice(&s.to_le_bytes());
    }
    b
}

/// A descriptor with SYSTEM as the owner, the administrators as the group,
/// and a DACL that allows `mask` to both.
pub(crate) fn system_descriptor(mask: u32) -> Vec<u8> {
    let mut aces = Vec::new();
    for who in [SYSTEM, ADMINISTRATORS] {
        let s = sid(who);
        let size = 8 + s.len();
        aces.push(0u8); // ACCESS_ALLOWED
        aces.push(0); // no inheritance
        aces.extend_from_slice(&(size as u16).to_le_bytes());
        aces.extend_from_slice(&mask.to_le_bytes());
        aces.extend_from_slice(&s);
    }
    let mut acl = vec![2u8, 0];
    acl.extend_from_slice(&((8 + aces.len()) as u16).to_le_bytes());
    acl.extend_from_slice(&2u16.to_le_bytes());
    acl.extend_from_slice(&[0, 0]);
    acl.extend_from_slice(&aces);

    let (owner, group) = (sid(SYSTEM), sid(ADMINISTRATORS));
    let dacl_at = 20u32;
    let owner_at = dacl_at + acl.len() as u32;
    let group_at = owner_at + owner.len() as u32;
    let mut b = vec![1u8, 0];
    // Self-relative, with a DACL present.
    b.extend_from_slice(&0x8004u16.to_le_bytes());
    b.extend_from_slice(&owner_at.to_le_bytes());
    b.extend_from_slice(&group_at.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&dacl_at.to_le_bytes());
    b.extend_from_slice(&acl);
    b.extend_from_slice(&owner);
    b.extend_from_slice(&group);
    b
}

/// The descriptor of a root directory that a user can read. It is the one
/// that Microsoft gives for the root of a system drive in KB 970789:
///
/// ```text
/// D:PAI(A;;FA;;;BA)(A;OICIIO;GA;;;BA)(A;;FA;;;SY)(A;OICIIO;GA;;;SY)
/// (A;OICI;0x1200a9;;;BU)(A;OICIIO;SDGXGWGR;;;AU)(A;;LC;;;AU)
/// ```
///
/// The same article sets the high integrity label, which is the SACL
/// S:(ML;OINPIO;NW;;;HI). The administrators are the owner, and SYSTEM is
/// the group.
pub(crate) fn root_descriptor() -> Vec<u8> {
    const OBJECT: u8 = 1;
    const CONTAINER: u8 = 2;
    const NO_PROPAGATE: u8 = 4;
    const INHERIT_ONLY: u8 = 8;
    const ALLOWED: u8 = 0;
    const LABEL: u8 = 0x11;
    const FULL: u32 = 0x001F_01FF;
    const GENERIC_ALL: u32 = 0x1000_0000;
    const READ_AND_EXECUTE: u32 = 0x0012_00A9;
    /// Delete, and the generic rights to read, write and execute.
    const MODIFY: u32 = 0xE001_0000;
    const ADD_DIRECTORY: u32 = 0x0000_0004;
    const NO_WRITE_UP: u32 = 1;
    let below = OBJECT | CONTAINER;
    let ace = |kind: u8, flags: u8, mask: u32, who: &[u8]| {
        let mut a = vec![kind, flags];
        a.extend_from_slice(&((8 + who.len()) as u16).to_le_bytes());
        a.extend_from_slice(&mask.to_le_bytes());
        a.extend_from_slice(who);
        a
    };
    let acl = |aces: &[Vec<u8>]| {
        let bytes = aces.concat();
        let mut a = vec![2u8, 0];
        a.extend_from_slice(&((8 + bytes.len()) as u16).to_le_bytes());
        a.extend_from_slice(&(aces.len() as u16).to_le_bytes());
        a.extend_from_slice(&[0, 0]);
        a.extend_from_slice(&bytes);
        a
    };
    let (system, administrators) = (sid(SYSTEM), sid(ADMINISTRATORS));
    let (users, authenticated) = (sid(USERS), sid(AUTHENTICATED_USERS));
    // S-1-16-12288, which is not in the NT authority.
    let mut high = sid(&[0x3000]);
    high[7] = 16;
    let sacl = acl(&[ace(
        LABEL,
        OBJECT | NO_PROPAGATE | INHERIT_ONLY,
        NO_WRITE_UP,
        &high,
    )]);
    let dacl = acl(&[
        ace(ALLOWED, 0, FULL, &administrators),
        ace(ALLOWED, below | INHERIT_ONLY, GENERIC_ALL, &administrators),
        ace(ALLOWED, 0, FULL, &system),
        ace(ALLOWED, below | INHERIT_ONLY, GENERIC_ALL, &system),
        ace(ALLOWED, below, READ_AND_EXECUTE, &users),
        ace(ALLOWED, below | INHERIT_ONLY, MODIFY, &authenticated),
        ace(ALLOWED, 0, ADD_DIRECTORY, &authenticated),
    ]);
    let sacl_at = 20u32;
    let dacl_at = sacl_at + sacl.len() as u32;
    let owner_at = dacl_at + dacl.len() as u32;
    let group_at = owner_at + administrators.len() as u32;
    let mut b = vec![1u8, 0];
    // Self-relative, with a DACL and a SACL. The DACL is protected, and its
    // entries went through the inheritance of Windows.
    b.extend_from_slice(&0x9414u16.to_le_bytes());
    for at in [owner_at, group_at, sacl_at, dacl_at] {
        b.extend_from_slice(&at.to_le_bytes());
    }
    b.extend_from_slice(&sacl);
    b.extend_from_slice(&dacl);
    b.extend_from_slice(&administrators);
    b.extend_from_slice(&system);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn the_descriptors_are_the_ones_that_windows_writes() {
        // Security IDs 256 and 257 of a volume that format of Windows 11 25H2
        // wrote on 2026-11-11.
        let read = "01000480480000005400000000000000140000000200340002000000000014008900120001010000000000051200000000001800890012000102000000000005200000002002000001010000000000051200000001020000000000052000000020020000";
        let read_write = "01000480480000005400000000000000140000000200340002000000000014009f011200010100000000000512000000000018009f0112000102000000000005200000002002000001010000000000051200000001020000000000052000000020020000";
        assert_eq!(system_descriptor(READ), hex(read));
        assert_eq!(system_descriptor(READ_WRITE), hex(read_write));
    }

    /// Each entry of the ACL at `at`: its type, its flags, its mask, and the
    /// authority and the numbers of its SID.
    fn entries(d: &[u8], at: usize) -> Vec<(u8, u8, u32, u8, Vec<u32>)> {
        let u16_at = |at: usize| u16::from_le_bytes([d[at], d[at + 1]]) as usize;
        let u32_at = |at: usize| u32::from_le_bytes(d[at..at + 4].try_into().unwrap());
        let end = at + u16_at(at + 2);
        let mut a = at + 8;
        let mut out = Vec::new();
        for _ in 0..u16_at(at + 4) {
            let numbers = (0..d[a + 9] as usize).map(|i| u32_at(a + 16 + 4 * i));
            out.push((d[a], d[a + 1], u32_at(a + 4), d[a + 15], numbers.collect()));
            a += u16_at(a + 2);
        }
        assert_eq!(a, end, "the entries fill the list");
        out
    }

    #[test]
    fn the_descriptor_of_the_root_has_the_entries_of_a_system_drive() {
        let d = root_descriptor();
        let u32_at = |at: usize| u32::from_le_bytes(d[at..at + 4].try_into().unwrap()) as usize;
        assert_eq!(&d[..4], &[1, 0, 0x14, 0x94]);
        assert_eq!(&d[u32_at(4)..u32_at(8)], &sid(&[32, 544])[..], "the owner");
        assert_eq!(&d[u32_at(8)..], &sid(&[18])[..], "the group");
        assert_eq!(entries(&d, u32_at(12)), [(0x11, 0x0D, 1, 16, vec![12288])]);
        assert_eq!(
            entries(&d, u32_at(16)),
            [
                (0, 0x00, 0x001F_01FF, 5, vec![32, 544]),
                (0, 0x0B, 0x1000_0000, 5, vec![32, 544]),
                (0, 0x00, 0x001F_01FF, 5, vec![18]),
                (0, 0x0B, 0x1000_0000, 5, vec![18]),
                (0, 0x03, 0x0012_00A9, 5, vec![32, 545]),
                (0, 0x0B, 0xE001_0000, 5, vec![11]),
                (0, 0x00, 0x0000_0004, 5, vec![11]),
            ]
        );
    }
}
