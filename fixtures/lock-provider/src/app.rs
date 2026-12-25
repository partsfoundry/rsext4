use rsext4::{
    Ext4FileSystem, Jbd2Dev, dir::get_inode_with_num, mkfile, mkfs, read_inode_data_into,
};

use crate::block_device::MemoryDisk;

const CONTENTS: &[u8] = b"rsext4 stand-alone fixture\n";

pub(crate) fn exercise_filesystem() {
    let mut device = Jbd2Dev::initial_jbd2dev(0, MemoryDisk::new(), true);
    mkfs(&mut device).expect("mkfs");
    let mut filesystem = Ext4FileSystem::mount(&mut device).expect("mount");
    mkfile(
        &mut device,
        &mut filesystem,
        "/known-inode",
        Some(CONTENTS),
        None,
    )
    .expect("mkfile /known-inode");
    let inode_number = get_inode_with_num(&mut filesystem, &mut device, "/known-inode")
        .expect("look up /known-inode")
        .expect("/known-inode exists")
        .0;
    let mut buffer = [0u8; 64];
    let count = read_inode_data_into(&mut device, &mut filesystem, inode_number, 0, &mut buffer)
        .expect("read the inode data");
    assert_eq!(
        count,
        CONTENTS.len(),
        "the read byte count matches the written contents"
    );
    assert_eq!(
        &buffer[..count],
        CONTENTS,
        "the read bytes match the written contents"
    );
}
