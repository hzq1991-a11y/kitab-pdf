//! Self-contained TrueType/PDF fixtures for malformed format 4 cmap segments.
//! No installed fonts, font-name lookup, or external binary fixture is used.
use std::collections::BTreeMap;

pub const PAGE_SIZE: (u32, u32) = (240, 100);
pub const DUPLICATE: &[(u16, u16, u16)] = &[
    (0x41, 0x41, 1),
    (0x42, 0x42, 2),
    (0x42, 0x42, 3),
    (0x43, 0x43, 4),
];
pub const UNSORTED_OVERLAP: &[(u16, u16, u16)] =
    &[(0x42, 0x42, 5), (0x40, 0x44, 1), (0x30, 0x30, 6)];

#[derive(Clone, Copy)]
pub enum FontMode {
    Unicode,
    Symbol,
    Indexed,
    UnusedBadRecord,
    Cid,
    /// A well-ordered cmap plus a malformed DMAP that read-fonts consults first.
    DmapDelta,
    /// A well-ordered cmap plus an equally well-ordered DMAP.
    DmapOrdered,
}

fn put16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_be_bytes());
}
fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
}
fn checksum(bytes: &[u8]) -> u32 {
    bytes.chunks(4).fold(0u32, |sum, chunk| {
        let mut word = [0; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

/// Encode [startCode, endCode, firstGlyph] segments in original order.
/// A standard FFFF -> glyph 0 sentinel is appended in every case.
fn format4(segments: &[(u16, u16, u16)], indexed: bool) -> Vec<u8> {
    let mut segments = segments.to_vec();
    segments.push((0xffff, 0xffff, 0));
    let n = segments.len();
    let array_len: usize = if indexed {
        segments
            .iter()
            .map(|&(start, end, _)| usize::from(end - start) + 1)
            .sum()
    } else {
        0
    };
    let mut bytes = vec![0; 16 + 8 * n + 2 * array_len];
    put16(&mut bytes, 0, 4);
    let length = bytes.len() as u16;
    put16(&mut bytes, 2, length);
    put16(&mut bytes, 6, (n * 2) as u16);
    let power = 1usize << n.ilog2();
    put16(&mut bytes, 8, (2 * power) as u16);
    put16(&mut bytes, 10, power.ilog2() as u16);
    put16(&mut bytes, 12, (2 * n - 2 * power) as u16);
    let mut array_index = 0;
    for (i, &(start, end, first)) in segments.iter().enumerate() {
        put16(&mut bytes, 14 + i * 2, end);
        put16(&mut bytes, 16 + n * 2 + i * 2, start);
        if indexed {
            // Nonzero range offset and nonzero delta. A zero array entry stays
            // .notdef even with the delta, rather than becoming another glyph.
            put16(&mut bytes, 16 + n * 4 + i * 2, (-1i16) as u16);
            put16(
                &mut bytes,
                16 + n * 6 + i * 2,
                (2 * (n - i + array_index)) as u16,
            );
            for code in start..=end {
                let gid = first.wrapping_add(code - start);
                let stored = if gid == 0 { 0 } else { gid + 1 };
                put16(&mut bytes, 16 + 8 * n + array_index * 2, stored);
                array_index += 1;
            }
        } else {
            put16(&mut bytes, 16 + n * 4 + i * 2, first.wrapping_sub(start));
        }
    }
    bytes
}

/// Serialize a valid sorted, disjoint first-owner comparison table. This is not
/// assumed to be MuPDF's policy for malformed input.
pub fn first_wins_control(segments: &[(u16, u16, u16)]) -> Vec<(u16, u16, u16)> {
    let mut mappings = BTreeMap::new();
    for &(start, end, first) in segments {
        assert!(start <= end && end < 0xffff);
        for code in start..=end {
            mappings
                .entry(code)
                .or_insert(first.wrapping_add(code - start));
        }
    }
    mappings
        .into_iter()
        .map(|(code, gid)| (code, code, gid))
        .collect()
}

fn rectangle(width: u16) -> Vec<u8> {
    // Four on-curve points: (0,0), (width,0), (width,700), (0,700).
    let mut bytes = vec![0; 34];
    put16(&mut bytes, 0, 1);
    put16(&mut bytes, 6, width);
    put16(&mut bytes, 8, 700);
    put16(&mut bytes, 10, 3);
    bytes[14..18].copy_from_slice(&[1, 1, 1, 1]);
    for (i, delta) in [0i16, width as i16, 0, -(width as i16)].iter().enumerate() {
        put16(&mut bytes, 18 + 2 * i, *delta as u16);
    }
    for (i, delta) in [0i16, 0, 700, 0].iter().enumerate() {
        put16(&mut bytes, 26 + 2 * i, *delta as u16);
    }
    bytes
}

fn build_cmap(tables: &[Vec<u8>], platform: u16, encoding: u16) -> Vec<u8> {
    let mut cmap = vec![0; 4 + 8 * tables.len()];
    put16(&mut cmap, 2, tables.len() as u16);
    for (index, subtable) in tables.iter().enumerate() {
        put16(&mut cmap, 4 + 8 * index, platform);
        put16(&mut cmap, 6 + 8 * index, encoding);
        let offset = cmap.len() as u32;
        put32(&mut cmap, 8 + 8 * index, offset);
        cmap.extend_from_slice(subtable);
    }
    cmap
}

/// Seven glyphs: .notdef is empty; GIDs 1..6 have distinct rectangle widths.
/// Every horizontal advance is exactly 600 at 1000 units per em.
fn font(segments: &[(u16, u16, u16)], mode: FontMode) -> Vec<u8> {
    let indexed = matches!(mode, FontMode::Indexed);
    let tables = match mode {
        // The first Windows (3,1) record maps every shown code. The second has
        // the SAME IDs but is never consulted for those codes.
        FontMode::UnusedBadRecord => vec![
            format4(&first_wins_control(segments), false),
            format4(segments, false),
        ],
        // Keep the cmap well ordered so only the DMAP delta can go wrong.
        FontMode::DmapDelta | FontMode::DmapOrdered => {
            vec![format4(&first_wins_control(segments), false)]
        }
        _ => vec![format4(segments, indexed)],
    };
    let platform = 3;
    let encoding = if matches!(mode, FontMode::Symbol) {
        0
    } else {
        1
    };
    let cmap = build_cmap(&tables, platform, encoding);

    let mut head = vec![0; 54];
    put32(&mut head, 0, 0x0001_0000);
    put32(&mut head, 12, 0x5f0f_3cf5);
    put16(&mut head, 18, 1000);
    put16(&mut head, 40, 500);
    put16(&mut head, 42, 700);
    put16(&mut head, 46, 8);
    put16(&mut head, 48, 2);
    put16(&mut head, 50, 1);
    let mut hhea = vec![0; 36];
    put32(&mut hhea, 0, 0x0001_0000);
    put16(&mut hhea, 4, 800);
    put16(&mut hhea, 6, (-200i16) as u16);
    put16(&mut hhea, 10, 600);
    put16(&mut hhea, 16, 500);
    put16(&mut hhea, 18, 1);
    put16(&mut hhea, 34, 7);
    let mut hmtx = vec![0; 28];
    for i in 0..7 {
        put16(&mut hmtx, i * 4, 600);
    }
    let mut glyf = Vec::new();
    let mut offsets = vec![0u32, 0];
    for width in [100, 180, 260, 340, 420, 500] {
        glyf.extend_from_slice(&rectangle(width));
        offsets.push(glyf.len() as u32);
    }
    let mut loca = vec![0; offsets.len() * 4];
    for (i, offset) in offsets.into_iter().enumerate() {
        put32(&mut loca, i * 4, offset);
    }
    let mut maxp = vec![0; 32];
    put32(&mut maxp, 0, 0x0001_0000);
    put16(&mut maxp, 4, 7);
    put16(&mut maxp, 6, 4);
    put16(&mut maxp, 8, 1);
    put16(&mut maxp, 14, 1);
    let mut post = vec![0; 32];
    put32(&mut post, 0, 0x0003_0000);
    let mut tables = vec![
        (*b"cmap", cmap),
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"post", post),
    ];
    if matches!(mode, FontMode::DmapDelta | FontMode::DmapOrdered) {
        // DMAP shares the cmap layout. read-fonts prefers a matching DMAP delta
        // over the cmap subtable, so an ambiguous delta is a real mapping input.
        let delta = if matches!(mode, FontMode::DmapDelta) {
            segments.to_vec()
        } else {
            first_wins_control(segments)
        };
        tables.push((
            *b"DMAP",
            build_cmap(&[format4(&delta, false)], platform, encoding),
        ));
    }
    let mut bytes = vec![0; 12 + tables.len() * 16];
    put32(&mut bytes, 0, 0x0001_0000);
    put16(&mut bytes, 4, tables.len() as u16);
    put16(&mut bytes, 6, 128);
    put16(&mut bytes, 8, 3);
    let mut head_offset = 0;
    for (i, (tag, data)) in tables.iter().enumerate() {
        let offset = bytes.len();
        let record = 12 + 16 * i;
        bytes[record..record + 4].copy_from_slice(tag);
        put32(&mut bytes, record + 4, checksum(data));
        put32(&mut bytes, record + 8, offset as u32);
        put32(&mut bytes, record + 12, data.len() as u32);
        if tag == b"head" {
            head_offset = offset;
        }
        bytes.extend_from_slice(data);
        while !bytes.len().is_multiple_of(4) {
            bytes.push(0);
        }
    }
    let adjustment = 0xb1b0_afbau32.wrapping_sub(checksum(&bytes));
    put32(&mut bytes, head_offset + 8, adjustment);
    bytes
}

fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut bytes = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    bytes.extend_from_slice(data);
    bytes.extend_from_slice(b"\nendstream");
    bytes
}
fn pdf(objects: Vec<Vec<u8>>) -> Vec<u8> {
    let mut bytes = b"%PDF-1.7\n%\x80\x80\x80\x80\n".to_vec();
    let mut offsets = vec![0];
    for (i, object) in objects.iter().enumerate() {
        offsets.push(bytes.len());
        bytes.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        bytes.extend_from_slice(object);
        bytes.extend_from_slice(b"\nendobj\n");
    }
    let xref = bytes.len();
    bytes.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for offset in &offsets[1..] {
        bytes.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    bytes.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    bytes
}

/// Page 0 uses original segments; page 1 is a first-wins control with the same
/// outlines/metrics. CID mode instead directly selects identical GIDs on both.
pub fn document(segments: &[(u16, u16, u16)], text: &[u8], mode: FontMode) -> Vec<u8> {
    build(segments, text, mode, false)
}

/// A clipping-only text show (Tr 7) whose glyph outline clips a later fill.
/// Nothing is painted by the text itself, so only that clip can expose a wrong
/// glyph selection.
pub fn document_clip(segments: &[(u16, u16, u16)], text: &[u8], mode: FontMode) -> Vec<u8> {
    build(segments, text, mode, true)
}

fn build(segments: &[(u16, u16, u16)], text: &[u8], mode: FontMode, clip: bool) -> Vec<u8> {
    let cid = matches!(mode, FontMode::Cid);
    let symbol = matches!(mode, FontMode::Symbol);
    let canonical = first_wins_control(segments);
    let code = |byte: u8| -> u16 {
        if cid {
            canonical
                .iter()
                .find(|&&(start, _, _)| start == u16::from(byte))
                .unwrap()
                .2
        } else {
            u16::from(byte)
        }
    };
    let hex: String = text
        .iter()
        .map(|&byte| {
            if cid {
                format!("{:04X}", code(byte))
            } else {
                format!("{byte:02X}")
            }
        })
        .collect();
    let content = if clip {
        // Tr 7 shows no ink, but later operations are clipped by its outlines.
        format!("0 g BT /F 50 Tf 20 20 Td 7 Tr <{hex}> Tj ET 0.2 0.6 0.8 rg 0 0 240 100 re f")
    } else {
        format!("1 g 0 0 240 100 re f 0.2 0.6 0.8 rg BT /F 50 Tf 20 20 Td <{hex}> Tj ET")
    };
    let mut unicode = String::from(
        "/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /D49Unicode def /CMapType 2 def\n",
    );
    unicode.push_str(if cid {
        "1 begincodespacerange <0000> <FFFF> endcodespacerange\n"
    } else {
        "1 begincodespacerange <00> <FF> endcodespacerange\n"
    });
    let codes: std::collections::BTreeSet<_> = text.iter().copied().collect();
    unicode.push_str(&format!("{} beginbfchar\n", codes.len()));
    for byte in codes {
        let source = if cid {
            format!("{:04X}", code(byte))
        } else {
            format!("{byte:02X}")
        };
        unicode.push_str(&format!("<{source}> <00{byte:02X}>\n"));
    }
    unicode.push_str("endbfchar\nendcmap CMapName currentdict /CMap defineresource pop end end\n");
    let widths = vec!["600"; 59].join(" ");
    let font_dict = |descriptor: u32| {
        if cid {
            format!("<< /Type /Font /Subtype /Type0 /BaseFont /D49Format4 /Encoding /Identity-H /DescendantFonts [{} 0 R] /ToUnicode 13 0 R >>", descriptor + 5).into_bytes()
        } else {
            let encoding = if symbol {
                ""
            } else {
                "/Encoding /WinAnsiEncoding"
            };
            format!("<< /Type /Font /Subtype /TrueType /BaseFont /D49Format4 {encoding} /FirstChar 32 /LastChar 90 /Widths [{widths}] /FontDescriptor {descriptor} 0 R /ToUnicode 13 0 R >>").into_bytes()
        }
    };
    let descriptor = |font_file| {
        let flags = if symbol { 4 } else { 32 };
        format!("<< /Type /FontDescriptor /FontName /D49Format4 /Flags {flags} /FontBBox [0 0 500 700] /ItalicAngle 0 /Ascent 800 /Descent -200 /CapHeight 700 /StemV 80 /MissingWidth 600 /FontFile2 {font_file} 0 R >>").into_bytes()
    };
    let malformed = font(segments, mode);
    let control = font(&canonical, mode);
    let mut objects = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 2 /Kids [3 0 R 4 0 R] >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 100] /Resources << /Font << /F 7 0 R >> >> /Contents 5 0 R >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 100] /Resources << /Font << /F 8 0 R >> >> /Contents 6 0 R >>".to_vec(),
        stream("", content.as_bytes()), stream("", content.as_bytes()),
        font_dict(9), font_dict(10), descriptor(11), descriptor(12),
        stream(&format!("/Length1 {}", malformed.len()), &malformed),
        stream(&format!("/Length1 {}", control.len()), &control),
        stream("", unicode.as_bytes()),
    ];
    if cid {
        for descriptor in [9, 10] {
            objects.push(format!("<< /Type /Font /Subtype /CIDFontType2 /BaseFont /D49Format4 /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor {descriptor} 0 R /CIDToGIDMap /Identity /DW 600 >>").into_bytes());
        }
    }
    pdf(objects)
}
