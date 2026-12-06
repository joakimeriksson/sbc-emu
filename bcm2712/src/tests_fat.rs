//! Test images: an MBR disk with one small FAT16 partition holding the given files (long
//! names), as a Raspberry Pi OS card's boot partition looks to the firmware.

/// The disk image (whole 512-byte sectors).
pub(crate) fn fat16_image(files: &[(&str, &[u8])]) -> Vec<u8> {
    const PART: usize = 1; // the partition's first sector
    const ROOT_ENTRIES: usize = 128;
    let clusters_needed: usize = files.iter().map(|(_, d)| d.len().div_ceil(512).max(1)).sum();
    let data_clusters = (clusters_needed + 16).max(4200); // enough clusters to be FAT16, not FAT12
    let fat_sectors = ((data_clusters + 2) * 2).div_ceil(512);
    let root_sectors = ROOT_ENTRIES * 32 / 512;
    let total = 1 + fat_sectors + root_sectors + data_clusters;
    let mut img = vec![0u8; (PART + total) * 512];
    // MBR: one FAT16 (LBA) partition
    let e = &mut img[446..462];
    e[4] = 0x0e;
    e[8..12].copy_from_slice(&(PART as u32).to_le_bytes());
    e[12..16].copy_from_slice(&(total as u32).to_le_bytes());
    img[510] = 0x55;
    img[511] = 0xaa;
    // boot sector
    let b = &mut img[PART * 512..PART * 512 + 512];
    b[11..13].copy_from_slice(&512u16.to_le_bytes());
    b[13] = 1; // sectors per cluster
    b[14..16].copy_from_slice(&1u16.to_le_bytes()); // reserved
    b[16] = 1; // FATs
    b[17..19].copy_from_slice(&(ROOT_ENTRIES as u16).to_le_bytes());
    b[19..21].copy_from_slice(&0u16.to_le_bytes());
    b[32..36].copy_from_slice(&(total as u32).to_le_bytes());
    b[22..24].copy_from_slice(&(fat_sectors as u16).to_le_bytes());
    let fat = (PART + 1) * 512;
    let root = fat + fat_sectors * 512;
    let data = root + root_sectors * 512;
    let mut cluster = 2usize;
    let mut slot = 0usize;
    for (k, (name, content)) in files.iter().enumerate() {
        let n = content.len().div_ceil(512).max(1);
        img[data + (cluster - 2) * 512..data + (cluster - 2) * 512 + content.len()].copy_from_slice(content);
        for c in cluster..cluster + n {
            let next: u16 = if c + 1 < cluster + n { (c + 1) as u16 } else { 0xffff };
            img[fat + c * 2..fat + c * 2 + 2].copy_from_slice(&next.to_le_bytes());
        }
        // long-name entries, last part first
        let units: Vec<u16> = name.encode_utf16().collect();
        let parts = units.len().div_ceil(13);
        for p in (0..parts).rev() {
            let e = &mut img[root + slot * 32..root + slot * 32 + 32];
            e[0] = (p + 1) as u8 | if p + 1 == parts { 0x40 } else { 0 };
            e[11] = 0x0f;
            for (i, off) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30].into_iter().enumerate() {
                let u = match units.get(p * 13 + i) { Some(&u) => u, None if p * 13 + i == units.len() => 0, None => 0xffff };
                e[off..off + 2].copy_from_slice(&u.to_le_bytes());
            }
            slot += 1;
        }
        let e = &mut img[root + slot * 32..root + slot * 32 + 32];
        e[0..11].copy_from_slice(format!("F{k:<7}BIN").as_bytes());
        e[11] = 0x20;
        e[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        e[28..32].copy_from_slice(&(content.len() as u32).to_le_bytes());
        slot += 1;
        cluster += n;
    }
    img
}
