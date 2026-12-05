//! Minimal test font with one nominal Unicode glyph and a triangle outline.
fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}

fn checksum(bytes: &[u8]) -> u32 {
    bytes.chunks(4).fold(0_u32, |sum, chunk| {
        let mut word = [0; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

pub fn font(character: char, width: u16) -> Vec<u8> {
    // cmap format 12: U+0041 -> GID 1.
    let mut cmap = vec![0; 97];
    put_u16(&mut cmap, 2, 2);
    put_u16(&mut cmap, 4, 0); // Unicode platform.
    put_u16(&mut cmap, 6, 4); // Full Unicode repertoire.
    put_u32(&mut cmap, 8, 20);
    put_u16(&mut cmap, 12, 0);
    put_u16(&mut cmap, 14, 5); // Variation sequences.
    put_u32(&mut cmap, 16, 48);
    put_u16(&mut cmap, 20, 12);
    put_u32(&mut cmap, 24, 28);
    put_u32(&mut cmap, 32, 1);
    put_u32(&mut cmap, 36, character as u32);
    put_u32(&mut cmap, 40, character as u32);
    put_u32(&mut cmap, 44, 1);
    // Format 14 offsets are relative to the start of that subtable (48).
    put_u16(&mut cmap, 48, 14);
    put_u32(&mut cmap, 50, 49);
    put_u32(&mut cmap, 54, 2);
    cmap[58..61].copy_from_slice(&[0x00, 0xFE, 0x00]);
    put_u32(&mut cmap, 61, 32); // FE00: default UVS table.
    cmap[69..72].copy_from_slice(&[0x0E, 0x01, 0x00]);
    put_u32(&mut cmap, 76, 40); // E0100: non-default UVS table.
    put_u32(&mut cmap, 80, 1);
    cmap[84..87].copy_from_slice(&[0, 0, 0x41]);
    put_u32(&mut cmap, 88, 1);
    cmap[92..95].copy_from_slice(&[0, 0, 0x41]);
    put_u16(&mut cmap, 95, 2);

    let mut head = vec![0; 54];
    put_u32(&mut head, 0, 0x0001_0000);
    put_u32(&mut head, 12, 0x5F0F_3CF5);
    put_u16(&mut head, 18, 1000);
    put_u16(&mut head, 46, 8); // lowestRecPPEM.
    put_u16(&mut head, 48, 2); // fontDirectionHint.
    let mut hhea = vec![0; 36];
    put_u32(&mut hhea, 0, 0x0001_0000);
    put_u16(&mut hhea, 4, 800);
    put_u16(&mut hhea, 6, (-200_i16) as u16);
    put_u16(&mut hhea, 10, 600);
    put_u16(&mut hhea, 18, 1);
    put_u16(&mut hhea, 34, 3);
    let mut hmtx = vec![0; 12];
    for index in 0..3 {
        put_u16(&mut hmtx, index * 4, width);
    }
    let mut maxp = vec![0; 32];
    put_u32(&mut maxp, 0, 0x0001_0000);
    put_u16(&mut maxp, 4, 3);
    put_u16(&mut maxp, 14, 1); // maxZones.
    let mut post = vec![0; 32];
    put_u32(&mut post, 0, 0x0003_0000);
    // One closed triangle for GID 1: (0,0), (500,0), (250,700).
    let mut triangle = vec![0; 30];
    put_u16(&mut triangle, 0, 1);
    put_u16(&mut triangle, 6, 500);
    put_u16(&mut triangle, 8, 700);
    put_u16(&mut triangle, 10, 2);
    triangle[14..17].copy_from_slice(&[1, 1, 1]);
    put_u16(&mut triangle, 19, 500);
    put_u16(&mut triangle, 21, (-250_i16) as u16);
    put_u16(&mut triangle, 27, 700);
    let mut loca = vec![0; 8];
    put_u16(&mut loca, 4, 15);
    put_u16(&mut loca, 6, 15);
    let tables = [
        (*b"cmap", cmap),
        (*b"glyf", triangle),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"post", post),
    ];
    let mut sfnt = vec![0; 12 + 16 * tables.len()];
    put_u32(&mut sfnt, 0, 0x0001_0000);
    put_u16(&mut sfnt, 4, 8);
    put_u16(&mut sfnt, 6, 128);
    put_u16(&mut sfnt, 8, 3);
    let mut head_offset = 0;
    for (index, (tag, data)) in tables.iter().enumerate() {
        let offset = sfnt.len();
        let record = 12 + index * 16;
        sfnt[record..record + 4].copy_from_slice(tag);
        put_u32(&mut sfnt, record + 4, checksum(data));
        put_u32(&mut sfnt, record + 8, offset as u32);
        put_u32(&mut sfnt, record + 12, data.len() as u32);
        if tag == b"head" {
            head_offset = offset;
        }
        sfnt.extend_from_slice(data);
        while !sfnt.len().is_multiple_of(4) {
            sfnt.push(0);
        }
    }
    let adjustment = 0xB1B0_AFBA_u32.wrapping_sub(checksum(&sfnt));
    put_u32(&mut sfnt, head_offset + 8, adjustment);
    sfnt
}
