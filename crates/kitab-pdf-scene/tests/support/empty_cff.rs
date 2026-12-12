//! Tiny CFF1 and PDF builders: all bytes are generated in Rust, without external fonts.
//! The CID charset maps CID 1/2/3 to GID 1/2/3. GID 1 reproduces ClearScan's
//! legal `[65, endchar]`; GID 3 fails on a missing local subroutine after ink.
use kitab_pdf_scene::hayro_syntax::Pdf;

fn index(objects: &[Vec<u8>]) -> Vec<u8> {
    if objects.is_empty() {
        return vec![0, 0];
    }
    let mut out = (objects.len() as u16).to_be_bytes().to_vec();
    out.push(2);
    let mut offset = 1_u16;
    out.extend_from_slice(&offset.to_be_bytes());
    for object in objects {
        offset += object.len() as u16;
        out.extend_from_slice(&offset.to_be_bytes());
    }
    for object in objects {
        out.extend_from_slice(object);
    }
    out
}
fn number(out: &mut Vec<u8>, value: usize) {
    out.push(29);
    out.extend_from_slice(&(value as i32).to_be_bytes());
}
fn top(charset: usize, chars: usize, fdarray: usize, fdselect: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for value in [391, 392, 0] {
        number(&mut out, value);
    }
    out.extend_from_slice(&[12, 30]); // ROS.
    number(&mut out, 4);
    out.extend_from_slice(&[12, 34]); // CIDCount.
    for (value, op) in [
        (charset, vec![15]),
        (chars, vec![17]),
        (fdarray, vec![12, 36]),
        (fdselect, vec![12, 37]),
    ] {
        number(&mut out, value);
        out.extend(op);
    }
    out
}
fn fd(private_offset: usize) -> Vec<u8> {
    let mut out = Vec::new();
    number(&mut out, 0);
    number(&mut out, private_offset);
    out.push(18);
    out
}

pub fn font() -> Vec<u8> {
    let name = index(&[b"EmptyCffRegression".to_vec()]);
    let strings = index(&[b"Adobe".to_vec(), b"Identity".to_vec()]);
    let charset = vec![0, 0, 1, 0, 2, 0, 3];
    let chars = index(&[
        vec![14],
        vec![204, 14], // 65 endchar: legitimate width-only empty glyph.
        vec![139, 139, 21, 239, 139, 139, 239, 39, 139, 5, 14],
        vec![139, 139, 21, 239, 239, 5, 139, 10], // Partial geometry before missing local subroutine.
    ]);
    let fdselect = vec![0, 0, 0, 0, 0]; // Format 0, every glyph uses FD 0.
    let prefix_len = 4 + name.len() + index(&[top(0, 0, 0, 0)]).len() + strings.len() + 2;
    let charset_at = prefix_len;
    let chars_at = charset_at + charset.len();
    let fdselect_at = chars_at + chars.len();
    let fdarray_at = fdselect_at + fdselect.len();
    let private_at = fdarray_at + index(&[fd(0)]).len();
    let mut out = vec![1, 0, 4, 4];
    out.extend(name);
    out.extend(index(&[top(charset_at, chars_at, fdarray_at, fdselect_at)]));
    out.extend(strings);
    out.extend([0, 0]); // No global subroutines.
    out.extend(charset);
    out.extend(chars);
    out.extend(fdselect);
    out.extend(index(&[fd(private_at)]));
    assert_eq!(out.len(), private_at);
    out
}
fn stream(data: &[u8], extras: &str) -> Vec<u8> {
    let mut out = format!("<< /Length {} {extras} >>\nstream\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream");
    out
}
/// `out_of_range` uses the existing CFF inverse CIDToGIDMap compatibility path
/// to select GID 400, while the font only contains four glyphs.
pub fn document(code: u16, rendering_mode: u8, out_of_range: bool) -> Pdf {
    let cmap = b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n/CMapName /EmptyUnicode def /CMapType 2 def\n1 begincodespacerange <0000> <FFFF> endcodespacerange\n4 beginbfchar <0000> <0041> <0001> <00300030> <0002> <0041> <0003> <0042> endbfchar\nendcmap CMapName currentdict /CMap defineresource pop end end";
    let mapping = if out_of_range {
        "/CIDToGIDMap 10 0 R"
    } else {
        ""
    };
    let mut gid_map = vec![0; 802];
    gid_map[800..802].copy_from_slice(&1_u16.to_be_bytes());
    let objects=vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << /Font << /F1 4 0 R >> >> /Contents 9 0 R >>".to_vec(),
        b"<< /Type /Font /Subtype /Type0 /BaseFont /EmptyCffRegression /Encoding /Identity-H /DescendantFonts [5 0 R] /ToUnicode 8 0 R >>".to_vec(),
        format!("<< /Type /Font /Subtype /CIDFontType0 /BaseFont /EmptyCffRegression /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor 6 0 R /DW 600 {mapping} >>").into_bytes(),
        b"<< /Type /FontDescriptor /FontName /EmptyCffRegression /Flags 4 /FontBBox [0 0 1000 1000] /ItalicAngle 0 /Ascent 800 /Descent -200 /CapHeight 800 /StemV 80 /FontFile3 7 0 R >>".to_vec(),
        stream(&font(), "/Subtype /CIDFontType0C"),
        stream(cmap,""),
        stream(format!("BT /F1 36 Tf {rendering_mode} Tr 20 100 Td <{code:04X}> Tj ET 0 0 200 200 re f").as_bytes(),""),
        stream(&gid_map,""),
    ];
    let mut bytes = b"%PDF-1.7\n".to_vec();
    let mut offsets = vec![0];
    for (i, object) in objects.iter().enumerate() {
        offsets.push(bytes.len());
        bytes.extend(format!("{} 0 obj\n", i + 1).as_bytes());
        bytes.extend(object);
        bytes.extend(b"\nendobj\n");
    }
    let xref = bytes.len();
    bytes.extend(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for offset in &offsets[1..] {
        bytes.extend(format!("{offset:010} 00000 n \n").as_bytes());
    }
    bytes.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    Pdf::new(bytes).expect("self-contained CID CFF PDF")
}
